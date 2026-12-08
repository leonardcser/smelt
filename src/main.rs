mod restart;
mod setup;
mod startup;
mod upgrade;

use clap::{ArgAction, Parser, Subcommand, ValueEnum};
use crossterm::ExecutableCommand;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

#[global_allocator]
static ALLOCATOR: smelt_core::allocator::Allocator = smelt_core::allocator::ALLOCATOR;

#[derive(Parser)]
#[command(name = "smelt", about = "Coding agent TUI", version = tui::DISPLAY)]
#[command(args_conflicts_with_subcommands = true, disable_version_flag = true)]
pub struct Args {
    /// Print the smelt build identity (same as `/version`).
    #[arg(short = 'v', long = "version", action = ArgAction::Version)]
    version_flag: Option<bool>,
    #[command(subcommand)]
    command: Option<Commands>,
    /// Run as if smelt was started in PATH
    // `startup::prepare_launch` applies it and `startup::clap_args` removes
    // it before clap parses, so it is declared, globally, only for `--help`.
    #[arg(short = 'C', long = "cwd", value_name = "PATH", global = true)]
    cwd: Option<PathBuf>,
    /// Initial message to send (auto-submits on startup)
    message: Option<String>,
    #[arg(
        long,
        value_name = "PATH",
        conflicts_with = "message",
        help = "Read the initial message from a UTF-8 file (auto-submits on startup)"
    )]
    prompt_file: Option<PathBuf>,
    #[arg(long, value_name = "PATH", help = "Path to a custom init.lua")]
    config: Option<String>,
    #[arg(
        short = 'w',
        long = "worktree",
        value_name = "NAME",
        num_args = 0..=1,
        default_missing_value = "",
        help = "Start in a managed git worktree, optionally named NAME"
    )]
    worktree: Option<String>,
    #[arg(long)]
    api_base: Option<String>,
    #[arg(long)]
    api_key_env: Option<String>,
    #[arg(
        long,
        value_name = "TYPE",
        help = "Provider type: openai-compatible, openai, codex, anthropic-compatible, anthropic, claude-code, copilot, kimi-code"
    )]
    r#type: Option<String>,
    #[arg(short, long)]
    model: Option<String>,
    #[arg(
        long,
        value_name = "MODE",
        help = "Initial agent mode (registered by Lua)"
    )]
    mode: Option<String>,
    #[arg(
        long,
        value_delimiter = ',',
        value_name = "MODES",
        help = "Modes available for cycling (comma-separated labels)"
    )]
    mode_cycle: Option<Vec<String>>,
    #[arg(
        long,
        value_name = "EFFORT",
        help = "Starting reasoning effort (known: off/low/medium/high/xhigh/max/ultra; provider-defined labels accepted)"
    )]
    reasoning_effort: Option<String>,
    #[arg(
        long,
        value_delimiter = ',',
        value_name = "LEVELS",
        help = "Reasoning effort levels for cycling (comma-separated known or provider-defined labels)"
    )]
    reasoning_cycle: Option<Vec<String>>,
    #[arg(long, value_name = "TEMP", help = "Sampling temperature")]
    temperature: Option<f64>,
    #[arg(long, value_name = "VALUE", help = "Top-p (nucleus) sampling")]
    top_p: Option<f64>,
    #[arg(long, value_name = "VALUE", help = "Top-k sampling")]
    top_k: Option<u32>,
    #[arg(long, help = "Request accelerated inference when supported")]
    fast: bool,
    #[arg(long, help = "Disable tool calling (model becomes chat-only)")]
    no_tool_calling: bool,
    #[arg(
        long,
        conflicts_with = "no_system_prompt",
        help = "Override the agent system prompt (string or file path); claude-code keeps host additions"
    )]
    system_prompt: Option<String>,
    #[arg(
        long,
        conflicts_with = "system_prompt",
        help = "Disable the agent system prompt and AGENTS.md instructions; claude-code keeps host additions"
    )]
    no_system_prompt: bool,
    #[arg(long, default_value = "info", value_name = "LEVEL")]
    log_level: String,
    #[arg(long, help = "Print performance timing summary on exit")]
    bench: bool,
    #[arg(
        long,
        help = "Run headless (no TUI), requires a message or --prompt-file"
    )]
    headless: bool,
    #[arg(
        long,
        conflicts_with = "headless",
        help = "Do not persist this interactive session or show it in resume lists"
    )]
    ephemeral: bool,
    #[arg(long, value_enum, default_value_t = OutputFormat::Text, help = "Headless output format")]
    format: OutputFormat,
    #[arg(long, value_enum, default_value_t = ColorMode::Auto, help = "Color output")]
    color: ColorMode,
    #[arg(long, help = "Show tool output in headless mode")]
    verbose: bool,
    #[arg(
        long,
        value_name = "KEY=VALUE",
        help = "Override a config setting (e.g. --set vim=true)"
    )]
    set: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum OutputFormat {
    Text,
    Json,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum ColorMode {
    Auto,
    Always,
    Never,
}

#[derive(Subcommand)]
enum Commands {
    /// Manage provider authentication (add providers, Codex, Copilot, or Kimi Code login/logout)
    Auth,
    /// Print configuration templates
    Config(ConfigArgs),
    /// Export canonical session data as JSONL
    Export(ExportArgs),
    /// Start the local session/request inspector web UI
    Inspect(InspectArgs),
    /// Inspect and maintain session storage
    Session(SessionArgs),
    /// Print public runtime status for running smelt processes
    Status(StatusArgs),
    /// Upgrade smelt from GitHub releases or main
    Upgrade(upgrade::UpgradeArgs),
}

#[derive(Debug, Clone, clap::Args)]
struct ConfigArgs {
    #[command(subcommand)]
    command: ConfigCommand,
}

#[derive(Debug, Clone, Subcommand)]
enum ConfigCommand {
    /// Print the default init.lua template to stdout
    Default,
    /// Load your init.lua without starting a session; exit 1 with the error
    /// if it fails
    Check {
        #[arg(long, value_name = "PATH", help = "Path to a custom init.lua")]
        config: Option<PathBuf>,
    },
}

#[derive(Debug, Clone, clap::Args)]
struct ExportArgs {
    #[command(subcommand)]
    command: ExportCommand,
}

#[derive(Debug, Clone, Subcommand)]
enum ExportCommand {
    /// Export semantic history rows as JSONL
    History(ExportJsonlArgs),
    /// Export request audit entries as JSONL
    Requests(ExportJsonlArgs),
}

#[derive(Debug, Clone, clap::Args)]
struct ExportJsonlArgs {
    /// Session id or unique prefix to export
    session: String,
    /// Output file path. Defaults to stdout.
    #[arg(long, short)]
    output: Option<PathBuf>,
}

#[derive(Debug, Clone, clap::Args)]
struct SessionArgs {
    #[command(subcommand)]
    command: SessionCommand,
}

#[derive(Debug, Clone, Subcommand)]
enum SessionCommand {
    /// Mark the current session complete after its turn succeeds
    Complete,
    /// Check database integrity and storage sizes without changing data
    Doctor(SessionDoctorArgs),
    /// Copy every saved session into a new consistent database file
    Backup(SessionBackupArgs),
}

#[derive(Debug, Clone, clap::Args)]
struct SessionDoctorArgs {
    /// Session id or unique prefix whose row counts to include
    session: Option<String>,
    /// Print machine-readable JSON
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Clone, clap::Args)]
struct SessionBackupArgs {
    /// New backup database path; existing files are never overwritten
    output: PathBuf,
}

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

#[derive(Debug, Clone, clap::Args)]
struct InspectArgs {
    /// Session id or prefix to open initially
    #[arg(long, short)]
    session: Option<String>,
    /// Fixed loopback port to bind instead of an ephemeral port
    #[arg(long)]
    port: Option<u16>,
    /// Force opening the browser even when GUI auto-detection is unavailable
    #[arg(long, conflicts_with = "no_open")]
    open: bool,
    /// Do not open a browser; only print the URL
    #[arg(long)]
    no_open: bool,
}

#[derive(Debug, Clone, clap::Args)]
struct StatusArgs {
    /// Running smelt process id to inspect
    #[arg(long, conflicts_with = "all")]
    pid: Option<u32>,
    /// Print every live smelt status file
    #[arg(long, conflicts_with = "pid", conflicts_with = "file")]
    all: bool,
    /// Print the status file path for --pid instead of reading it
    #[arg(long, requires = "pid", conflicts_with = "json")]
    file: bool,
    /// Print the status directory path instead of reading statuses
    #[arg(long, conflicts_with_all = ["pid", "all", "file", "json"])]
    dir: bool,
    /// Print machine-readable JSON
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Clone, Parser)]
#[command(
    name = "smelt status",
    about = "Print public runtime status for running smelt processes"
)]
struct FastStatusArgs {
    #[command(flatten)]
    status: StatusArgs,
}
fn inspect_url(base_url: &str, session: Option<&str>) -> Result<String, String> {
    let Some(session) = session else {
        return Ok(base_url.to_string());
    };
    if !tui::inspect_server::is_safe_session_ref(session) {
        return Err(
            "session must be a lowercase hexadecimal ID or prefix of at least 4 characters"
                .to_string(),
        );
    }
    Ok(format!("{base_url}?session={session}"))
}

async fn run_inspect_command(args: InspectArgs) {
    let mut server = match tui::inspect_server::Server::start_on_port(args.port).await {
        Ok(server) => server,
        Err(err) => {
            eprintln!("error: failed to start inspector: {err}");
            std::process::exit(1);
        }
    };
    let url = match inspect_url(&server.url(), args.session.as_deref()) {
        Ok(url) => url,
        Err(err) => {
            server.stop().await;
            eprintln!("error: {err}");
            std::process::exit(2);
        }
    };

    println!("Smelt inspector: {url}");
    if args.no_open {
        println!("Browser auto-open disabled; press Ctrl-C to stop.");
    } else if args.open {
        match engine::opener::open_url(&url) {
            Ok(()) => println!("Opened inspector in your browser."),
            Err(err) => eprintln!("warning: could not open browser: {err}"),
        }
        println!("Press Ctrl-C to stop.");
    } else {
        match engine::opener::open_url_if_available(&url) {
            engine::opener::OpenResult::Opened => {
                println!("Opened inspector in your browser. Press Ctrl-C to stop.");
            }
            engine::opener::OpenResult::Unavailable(reason) => {
                println!("Browser auto-open unavailable ({reason}); press Ctrl-C to stop.");
            }
            engine::opener::OpenResult::Failed(err) => {
                eprintln!("warning: could not open browser: {err}");
                println!("Press Ctrl-C to stop.");
            }
        }
    }

    let _ = tokio::signal::ctrl_c().await;
    server.stop().await;
}

fn print_status_json<T: serde::Serialize>(value: &T) -> Result<(), String> {
    let stdout = std::io::stdout();
    let mut handle = stdout.lock();
    serde_json::to_writer(&mut handle, value).map_err(|err| err.to_string())?;
    use std::io::Write;
    writeln!(handle).map_err(|err| err.to_string())
}

fn print_status_text(status: &smelt_core::public_status::PublicStatus) {
    println!("pid: {}", status.pid);
    println!("state: {}", status.state.as_str());
    if let Some(reason) = status.reason {
        println!("reason: {}", reason.as_str());
    }
    println!("focus: {}", status.focus.as_str());
    if let Some(cwd) = &status.cwd {
        println!("cwd: {cwd}");
    }
    if let Some(session_id) = &status.session_id {
        println!("session_id: {session_id}");
    }
    if let Some(mode) = &status.mode {
        println!("mode: {mode}");
    }
    println!("updated_at_ms: {}", status.updated_at_ms);
}

fn print_statuses_text(statuses: &[smelt_core::public_status::PublicStatus]) {
    if statuses.is_empty() {
        println!("no running smelt processes found");
        return;
    }
    println!(
        "{:<8} {:<15} {:<15} {:<10} CWD",
        "PID", "STATE", "REASON", "FOCUS"
    );
    for status in statuses {
        let reason = status.reason.map(|reason| reason.as_str()).unwrap_or("-");
        let cwd = status.cwd.as_deref().unwrap_or("-");
        println!(
            "{:<8} {:<15} {:<15} {:<10} {}",
            status.pid,
            status.state.as_str(),
            reason,
            status.focus.as_str(),
            cwd
        );
    }
}

fn run_status_command(args: StatusArgs) {
    if args.dir {
        println!("{}", smelt_core::public_status::status_dir().display());
        return;
    }

    let result = if args.all {
        smelt_core::public_status::read_all_statuses().map(|statuses| {
            if args.json {
                print_status_json(&statuses)
            } else {
                print_statuses_text(&statuses);
                Ok(())
            }
        })
    } else {
        let Some(pid) = args.pid else {
            eprintln!("error: status requires --pid <PID> or --all");
            std::process::exit(2);
        };
        if args.file {
            println!(
                "{}",
                smelt_core::public_status::status_path_for_pid(pid).display()
            );
            return;
        }
        smelt_core::public_status::read_status_for_pid(pid).map(|status| {
            if args.json {
                print_status_json(&status)
            } else {
                print_status_text(&status);
                Ok(())
            }
        })
    }
    .and_then(|inner| inner.map_err(std::io::Error::other));
    if let Err(err) = result {
        eprintln!("error: {err}");
        std::process::exit(1);
    }
}

/// The `autoupgrade_channel` setting from the user's init.lua, or `config`
/// when given. Project config is not loaded: a repository must not choose
/// which smelt build gets installed.
fn configured_upgrade_channel(
    mut lua: smelt_core::lua::LuaRuntime,
    config: Option<String>,
) -> Result<upgrade::Channel, String> {
    if let Some(path) = config {
        lua.set_init_lua_path(PathBuf::from(path));
    }
    let settings = tui::lua::LuaRuntime::user_settings(lua)
        .map_err(|err| format!("{err}\nhint: fix the config, or pass --channel stable|unstable"))?;
    Ok(match settings.autoupgrade_channel.as_str() {
        "unstable" => upgrade::Channel::Unstable,
        _ => upgrade::Channel::Stable,
    })
}

fn run_config_command(args: ConfigArgs, mut lua: smelt_core::lua::LuaRuntime) {
    match args.command {
        ConfigCommand::Default => setup::print_default_config(),
        ConfigCommand::Check { config } => {
            if let Some(path) = config {
                lua.set_init_lua_path(path);
            }
            if let Err(err) = tui::lua::LuaRuntime::user_settings(lua) {
                eprintln!("error: {err}");
                std::process::exit(1);
            }
        }
    }
}

fn run_export_command(args: ExportArgs) {
    let sessions = smelt_core::session::storage();
    let result = match args.command {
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
    let sessions = smelt_core::session::storage();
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
        print_status_json(&output)?;
    } else {
        print_doctor_output(&output);
    }
    if output.issues.is_empty() {
        Ok(())
    } else {
        Err("session database failed its integrity check".into())
    }
}

async fn run_session_command(args: SessionArgs) {
    let result = match args.command {
        SessionCommand::Complete => {
            smelt_core::session_control::complete_from_env()
                .await
                .map(|()| {
                    println!(
                        "session completion requested; applies when the current work succeeds"
                    );
                })
        }
        SessionCommand::Doctor(args) => run_session_doctor(args),
        SessionCommand::Backup(args) => smelt_core::session::storage()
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

fn maybe_run_fast_status_command() -> bool {
    let mut args = std::env::args_os();
    let Some(program) = args.next() else {
        return false;
    };
    if args.next().as_deref() != Some(std::ffi::OsStr::new("status")) {
        return false;
    }

    let parse_args = std::iter::once(format!("{} status", program.to_string_lossy()).into())
        .chain(args)
        .collect::<Vec<std::ffi::OsString>>();
    match FastStatusArgs::try_parse_from(parse_args) {
        Ok(args) => run_status_command(args.status),
        Err(err) => err.exit(),
    }
    true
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

fn restore_canonical_session_cwd_for_launch(
    env: &engine::env::RuntimeEnv,
    id_or_prefix: &str,
) -> Option<PathBuf> {
    let sessions = smelt_core::session::SessionStorage::from_env(env);
    let meta = sessions.load_meta(id_or_prefix).ok()?;
    let requested = meta.cwd.as_deref()?.trim();
    if requested.is_empty() {
        return None;
    }
    let cwd = std::fs::canonicalize(requested).ok()?;
    if !cwd.is_dir() || std::env::set_current_dir(&cwd).is_err() {
        return None;
    }
    std::env::set_var("PWD", &cwd);
    env.set_cwd(cwd.clone());
    Some(cwd)
}

fn main() {
    // Keep the token out of environment snapshots, Lua and child processes.
    // Do this before starting any threads.
    let program_resume_token = std::env::var_os(tui::program_resume::TOKEN_ENV);
    std::env::remove_var(tui::program_resume::TOKEN_ENV);
    let program_resume = program_resume_token
        .clone()
        .and_then(tui::program_resume::ProgramResume::new);
    // Before an upgrade can replace it: afterwards some platforms name the
    // running image after its deleted file.
    let exe = std::env::current_exe().ok();
    smelt_core::allocator::configure();
    upgrade::cleanup_stale_staging();
    std::panic::set_hook(Box::new(|info| {
        let _ = std::io::stdout().execute(crossterm::event::DisableMouseCapture);
        let _ = std::io::stdout().execute(crossterm::terminal::LeaveAlternateScreen);
        let _ = crossterm::terminal::disable_raw_mode();
        let _ = std::io::stdout().execute(crossterm::event::DisableBracketedPaste);
        let _ = std::io::stdout().execute(crossterm::event::DisableFocusChange);
        let _ = std::io::stdout().execute(crossterm::cursor::Show);
        eprintln!("{info}");
    }));

    if maybe_run_fast_status_command() {
        return;
    }

    if std::env::args_os().any(|arg| arg == "--bench") {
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
    if maybe_run_lsp_daemon_command(&runtime) {
        return;
    }
    let restart = runtime.block_on(async_main(program_resume));
    // Background work ends with the runtime, as it does on exit.
    drop(runtime);
    if let Some((argv, config)) = restart {
        let Some(exe) = exe else {
            eprintln!("smelt: restart failed: cannot locate the smelt executable");
            std::process::exit(1);
        };
        let restart = restart::Restart::new(exe, argv, config, program_resume_token);
        let hint = restart.hint();
        let error = restart.run();
        eprintln!("smelt: restart failed: {error}");
        if let Some(hint) = hint {
            eprintln!("\nresume with:\n{hint}\n");
        }
        std::process::exit(1);
    }
}

/// Returns the command that continues the session when it asked to restart,
/// and the `--config` path it loaded.
async fn async_main(
    program_resume: Option<tui::program_resume::ProgramResume>,
) -> Option<(Vec<String>, Option<PathBuf>)> {
    let environment_startup = smelt_perf::perf::begin("startup:environment");
    let env = Arc::new(engine::env::RuntimeEnv::snapshot());
    drop(environment_startup);

    // An upgrade of the session database rewrites every session once, before
    // the terminal UI takes the screen. Other failures surface on first use.
    if let Err(err @ smelt_store::StoreError::UpgradeBlocked { .. }) =
        smelt_core::session::SessionStorage::from_env(&env)
            .store()
            .prepare(|| eprintln!("smelt: upgrading saved sessions, once; this can take a minute"))
    {
        eprintln!("error: {err}");
        std::process::exit(1);
    }

    // Mirror the embedded runtime tree to the user data directory's `builtins/` tree
    // on first launch / after a version bump, so the `customize` skill
    // can point the agent at on-disk source for inspection. Nothing reads the
    // mirror during startup, so it is written off the startup path. Best-effort:
    // a failure here just means the skill's example links won't resolve,
    // not that smelt can't run.
    let data_dir = env.data_dir().clone();
    std::thread::spawn(move || {
        if let Err(e) = smelt_core::lua::ensure_builtins_extracted(&data_dir) {
            engine::log::entry(
                engine::log::Level::Warn,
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
    //   2. Extend the auto-derived clap `Command` with those specs and
    //      parse argv. Static flags from `Args` still resolve through
    //      the derive; Lua flag values land in `cli_flag_values` for
    //      `smelt.cli.get(name)` to read back.
    //
    // We do the early run BEFORE detecting the `auth` subcommand
    // because clap can't know about Lua flags until early has fired.
    let lua_early_startup = smelt_perf::perf::begin("startup:lua_early");
    let startup::Launch {
        mut cwd,
        initial_message,
        frontend,
    } = startup::prepare_launch(std::env::args_os(), env.cwd());
    env.set_cwd(cwd.clone());
    let mut lua_runtime = smelt_core::lua::LuaRuntime::new_for_runtime(
        &env,
        frontend,
        None,
        std::env::var_os("SMELT_RUNTIME_DIR").map(std::path::PathBuf::from),
        Some(cwd.clone()),
    );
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
    let (mut args, lua_flag_values, lua_command) =
        parse_with_lua_flags(&lua_flag_specs, &lua_command_specs);
    let startup_resume = lua_flag_values.get("resume").and_then(|value| match value {
        tui::FlagValue::String(id) if !id.is_empty() => Some(id.clone()),
        _ => None,
    });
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
            Commands::Config(config_args) => {
                run_config_command(config_args, lua_runtime);
                return None;
            }
            Commands::Export(export_args) => {
                run_export_command(export_args);
                return None;
            }
            Commands::Inspect(inspect_args) => {
                run_inspect_command(inspect_args).await;
                return None;
            }
            Commands::Session(session_args) => {
                run_session_command(session_args).await;
                return None;
            }
            Commands::Status(status_args) => {
                run_status_command(status_args);
                return None;
            }
            Commands::Upgrade(upgrade_args) => {
                let config = args.config.take();
                upgrade::run_upgrade_command(upgrade_args, || {
                    configured_upgrade_channel(lua_runtime, config)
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
    if args.headless && initial_message.is_none() {
        eprintln!("error: --headless requires a message argument or --prompt-file");
        std::process::exit(1);
    }
    debug_assert_eq!(
        frontend == smelt_core::FrontendKind::Headless,
        args.headless,
        "argv pre-scan and clap disagree on --headless"
    );
    // A Lua subcommand such as `smelt diff` runs its plugin's UI without an
    // agent session: nothing to resume, set up, persist or publish.
    let agent_session = lua_command.is_none();
    if !agent_session {
        args.ephemeral = true;
    }

    if !args.headless {
        if let Some(restored_cwd) = startup_resume
            .as_deref()
            .and_then(|id| restore_canonical_session_cwd_for_launch(&env, id))
        {
            cwd = restored_cwd;
        }
    }
    // Git runs while Lua loads; the workspace reads the result when it is built.
    smelt_worktree::ProjectSnapshot::prefetch(env.cwd().to_path_buf());

    let resolution_startup = smelt_perf::perf::begin("startup:resolution");
    if let Some(ref path) = args.config {
        lua_runtime.set_init_lua_path(std::path::PathBuf::from(path));
    }
    let restart_config = lua_runtime
        .configured_init_lua_path()
        .map(std::path::Path::to_path_buf);

    // First-run wizard: only prompt when startup has no provider source at all:
    // no provider CLI overrides, no config file, and no stored OAuth login.
    // The wizard writes to init.lua; load_user_config picks it up below.
    let init_lua = args
        .config
        .as_deref()
        .map(std::path::PathBuf::from)
        .or_else(|| Some(env.config_dir().join("init.lua")));
    let has_provider_cli_flags = args.api_base.is_some()
        || args.api_key_env.is_some()
        || args.r#type.is_some()
        || args.model.is_some();
    if !args.headless
        && agent_session
        && !has_provider_cli_flags
        && args.config.is_none()
        && init_lua.as_deref().is_some_and(|p| !p.exists())
        && !setup::has_authed_provider()
        && !setup::run_initial_setup(init_lua.as_deref().unwrap()).await
    {
        std::process::exit(1);
    }

    let clock: Arc<dyn engine::clock::Clock> = Arc::new(engine::clock::RealClock);
    let (resolved_startup, project_trust) = if args.headless {
        tui::lua::register_host_extensions(&mut lua_runtime);
        lua_runtime.load_host_bootstrap();
        lua_runtime.load_host_autoload();
        lua_runtime.load_user_config();
        lua_runtime.load_global_plugins();
        let project_trust = lua_runtime.load_project_config(&cwd);
        if let Some(err) = lua_runtime.load_error() {
            eprintln!("error: {err}");
            std::process::exit(1);
        }
        let resolved = startup::resolve(
            &args,
            lua_runtime.to_config(),
            &lua_runtime.mode_names(),
            &env,
        );
        (resolved, project_trust)
    } else {
        let inputs = startup::parse(&args, &env);
        let project_trust = lua_runtime.project_trust_state(&cwd);
        let resolved = startup::resolve_provisional(
            &inputs,
            lua_runtime.to_config(),
            &lua_runtime.mode_names(),
        );
        (resolved, project_trust)
    };

    let startup::ResolvedStartup {
        runtime,
        startup_overrides,
        startup_selections,
        managed_models,
        startup_auth_error,
    } = resolved_startup;
    // Language servers serve the agent's tools; a Lua subcommand has none.
    if agent_session {
        lua_runtime
            .shared()
            .lsp
            .configure_detached(runtime.lsp.clone(), &cwd, env.home());
    }

    if let Some(level) = engine::log::parse_level(&args.log_level) {
        engine::log::set_level(level);
    } else {
        eprintln!(
            "warning: invalid --log-level {}, defaulting to info",
            args.log_level
        );
    }

    if !args.headless {
        smelt_perf::perf::record_value("startup:syntax_warmup_scheduled", 1);
        std::thread::spawn(tui::warm_up_syntect);
    }

    if args.headless && runtime.active_model().is_none() {
        eprintln!(
            "error: no model is available from static configuration or managed-provider cache"
        );
        std::process::exit(1);
    }
    if args.headless && startup_auth_error.is_some() {
        eprintln!(
            "error: {}",
            startup_auth_error.as_deref().unwrap_or_default()
        );
        std::process::exit(1);
    }
    drop(resolution_startup);

    // Share one client across TUI startup tasks (auth refresh and
    // context-window fetch). Headless uses only the engine's client. Loading
    // TLS roots takes milliseconds, so it overlaps service startup.
    let startup_http_client = (!args.headless).then(|| {
        std::thread::spawn(|| {
            smelt_provider::http_client_builder()
                .user_agent(concat!("smelt/", env!("CARGO_PKG_VERSION")))
                .build()
                .unwrap_or_else(|_| smelt_provider::http_client())
        })
    });
    let services_startup = smelt_perf::perf::begin("startup:services");
    let shared_session: Arc<Mutex<Option<tui::app::SharedSessionState>>> =
        Arc::new(Mutex::new(None));
    let (app_event_tx, app_event_rx) = tokio::sync::mpsc::unbounded_channel();
    let headless_cancel = Arc::new(tokio::sync::Notify::new());

    {
        let shared = shared_session.clone();
        let is_headless = args.headless;
        let headless_cancel = headless_cancel.clone();
        let app_event_tx = app_event_tx.clone();
        tokio::spawn(async move {
            #[cfg(unix)]
            {
                use tokio::signal::unix::{signal, SignalKind};
                let mut sigint =
                    signal(SignalKind::interrupt()).expect("failed to install SIGINT handler");
                let mut sigterm =
                    signal(SignalKind::terminate()).expect("failed to install SIGTERM handler");
                tokio::select! {
                    _ = sigint.recv() => {}
                    _ = sigterm.recv() => {}
                }
            }
            #[cfg(not(unix))]
            {
                tokio::signal::ctrl_c().await.ok();
            }
            if is_headless {
                headless_cancel.notify_one();
                return;
            }
            if app_event_tx
                .send(tui::app::AppEvent::ShutdownSignal)
                .is_ok()
            {
                return;
            }
            let resume = shared.lock().ok().and_then(|guard| {
                guard
                    .as_ref()
                    .and_then(|session| session.resume_argv.as_deref())
                    .and_then(smelt_core::process::shell_join)
            });
            let _ = std::io::stdout().execute(crossterm::event::DisableMouseCapture);
            let _ = std::io::stdout().execute(crossterm::terminal::LeaveAlternateScreen);
            let _ = crossterm::terminal::disable_raw_mode();
            let _ = std::io::stdout().execute(crossterm::event::DisableBracketedPaste);
            let _ = std::io::stdout().execute(crossterm::event::DisableFocusChange);
            if let Some(resume) = resume {
                eprintln!("\nresume with:\n{resume}\n");
            }
            std::process::exit(0);
        });
    }

    let cwd = env.cwd();
    let instructions = if args.no_system_prompt {
        None
    } else {
        tui::instructions::load(env.config_dir(), &cwd)
    };
    // Track the source path when `--system-prompt` points at a file so
    // `/reload` can re-read it. Inline strings keep `system_prompt_path = None`.
    let mut system_prompt_path: Option<std::path::PathBuf> = None;
    let system_prompt_override = if args.no_system_prompt {
        Some(String::new())
    } else {
        args.system_prompt.take().map(|s| {
            let path = std::path::Path::new(&s);
            if path.is_file() {
                let pb = path.to_path_buf();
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
    let (prompt_inputs, skill_loader) = tui::prompt_inputs::PromptInputs::load(
        &env,
        skill_extra_paths,
        system_prompt_path,
        instructions,
        system_prompt_override,
    );

    // Always create the manager (even with no servers) so `/reload` can
    // add servers later through `smelt.mcp.register` and the dispatcher
    // sees them live without the engine having to restart. Desired slots are
    // published now; process launch and tool discovery continue asynchronously.
    // Without an agent session no tool runs, so no MCP server starts.
    let no_servers = std::collections::HashMap::new();
    let mcp_servers = if agent_session {
        &runtime.mcp
    } else {
        &no_servers
    };
    let mcp_manager = smelt_core::mcp::McpManager::start_detached(mcp_servers, &cwd);
    // A Lua subcommand runs no agent, so no engine starts behind it.
    let engine_handle = if agent_session {
        let dispatcher: Box<dyn engine::tools::ToolDispatcher> = Box::new(
            smelt_core::mcp::dispatcher::McpDispatcher::new(Arc::clone(&mcp_manager)),
        );
        engine::start(
            engine::EngineConfig {
                instructions: prompt_inputs.instructions.clone(),
                system_prompt_override: prompt_inputs.system_prompt_override.clone(),
                system_prompt_behavior: if args.headless {
                    engine::SystemPromptBehavior::Autonomous
                } else {
                    engine::SystemPromptBehavior::Interactive
                },
                host_callbacks: engine::HostCallbacks::Enabled,
                skill_section: prompt_inputs.skill_section.clone(),
                ..engine::EngineConfig::new(cwd.clone(), Arc::clone(&clock))
            },
            dispatcher,
        )
    } else {
        engine::EngineHandle::idle()
    };
    drop(services_startup);

    let color_mode = match args.color {
        ColorMode::Auto => smelt_core::ColorMode::Auto,
        ColorMode::Always => smelt_core::ColorMode::Always,
        ColorMode::Never => smelt_core::ColorMode::Never,
    };

    if args.headless {
        let output_format = match args.format {
            OutputFormat::Text => smelt_core::OutputFormat::Text,
            OutputFormat::Json => smelt_core::OutputFormat::Json,
        };
        let capabilities = engine::SystemPromptCapabilities::from_tool_calling(
            runtime
                .active_model()
                .is_none_or(|model| model.config.tool_calling()),
        );
        let mut core = smelt_core::Core::new(
            runtime,
            startup_overrides,
            engine_handle,
            lua_runtime.shared().frontend(),
            Arc::clone(&clock),
            Arc::clone(&env),
        );
        core.permissions
            .set_project(&smelt_worktree::project_context(
                &cwd,
                Some(std::path::Path::new(&core.config.settings.worktree_root)),
            ));
        core.permissions
            .set_artifacts(core.sessions.store().artifacts_dir());
        core.skills = Some(Arc::clone(&skill_loader));
        core.mcp = Some(Arc::clone(&mcp_manager));
        let fragments = lua_runtime.system_prompt_fragments();
        let native_prompt = engine::build_native_system_prompt(
            prompt_inputs.system_prompt_override.as_deref(),
            prompt_inputs.instructions.as_ref(),
            skill_loader.native_prompt_section(),
            &fragments,
        );
        let mut headless_system_prompt = engine::assemble_system_prompt(
            prompt_inputs.system_prompt_override.as_deref(),
            engine::SystemPromptBehavior::Autonomous,
            capabilities,
            prompt_inputs.instructions_text(),
            prompt_inputs.skill_section.as_deref(),
        );
        if !fragments.is_empty() {
            headless_system_prompt.push_str("\n\n");
            headless_system_prompt.push_str(&fragments.join("\n\n"));
        }
        let headless_lua = Some(lua_runtime);
        let sink = smelt_core::HeadlessSink::new(output_format, color_mode, args.verbose);
        let mut headless = smelt_core::HeadlessApp::new(
            core,
            sink,
            headless_system_prompt,
            capabilities,
            headless_lua,
        )
        .with_native_prompt(native_prompt);
        let mcp_readiness = mcp_manager
            .wait_until_ready(smelt_core::mcp::STARTUP_DISCOVERY_WAIT)
            .await;
        let unavailable_mcp = mcp_manager
            .unavailable_servers()
            .into_iter()
            .map(|(name, status)| format!("{name} ({})", status.as_str()))
            .collect::<Vec<_>>();
        if !unavailable_mcp.is_empty() {
            let reason = if matches!(
                mcp_readiness,
                smelt_core::mcp::McpReadiness::TimedOut { .. }
            ) {
                "discovery is still in progress"
            } else {
                "discovery failed"
            };
            eprintln!(
                "warning: MCP tool {reason} for {}; continuing without those tools",
                unavailable_mcp.join(", ")
            );
        }
        let exit = headless
            .run_oneshot(initial_message.unwrap(), headless_cancel)
            .await;
        headless.core.engine.shutdown().await;
        if exit != smelt_core::HeadlessExit::Success {
            std::process::exit(exit.code());
        }
    } else {
        let startup_http_client = startup_http_client
            .expect("the TUI starts its HTTP client")
            .join()
            .expect("build startup HTTP client");
        let tui_construct_startup = smelt_perf::perf::begin("startup:tui_construct");
        let session_persistence = if args.ephemeral {
            match tui::app::SessionPersistence::ephemeral() {
                Ok(persistence) => persistence,
                Err(err) => {
                    eprintln!("error: failed to create ephemeral session directory: {err}");
                    std::process::exit(1);
                }
            }
        } else {
            tui::app::SessionPersistence::persistent()
        };
        let lua_runtime = tui::lua::LuaRuntime::from_core(lua_runtime);
        let mut app = tui::app::TuiApp::new(
            runtime,
            startup_overrides,
            engine_handle,
            shared_session,
            lua_runtime,
            project_trust,
            Arc::clone(&clock),
            Arc::clone(&env),
            tui::app::TuiAppOptions {
                app_events: Some((app_event_tx, app_event_rx)),
                managed_models: Some(managed_models),
                skills: Some(Arc::clone(&skill_loader)),
                mcp: Some(Arc::clone(&mcp_manager)),
                prompt_inputs: Some(prompt_inputs),
                startup_selections,
                session_persistence,
            },
        );
        drop(tui_construct_startup);
        let stderr_redirect = StderrRedirect::start();

        // A blank line under the shell command sets off what the session
        // prints when it exits, such as its resume hint. A Lua subcommand
        // prints only an error, which goes right under the command.
        if agent_session {
            println!();
        }
        app.run(startup_http_client, initial_message, program_resume)
            .await;
        drop(stderr_redirect);
        // Fire `smelt.lifecycle.on("shutdown", fn)` hooks. The TUI is torn
        // down at this point so stdout is in cooked mode - plugins (e.g.
        // the bundled resume-hint banner) can `print(...)` straight to the
        // user's terminal scrollback.
        let (shutdown_errors, flush_error) = app.shutdown_lua();
        for error in shutdown_errors {
            eprintln!("smelt: {error}");
        }
        if let Some(error) = flush_error {
            eprintln!("smelt: flush persistent state: {error}");
        }
        if let Some(exit) = app.quit_exit() {
            if let Some(ref message) = exit.message {
                eprintln!("{message}");
            }
            if exit.code != 0 {
                smelt_perf::perf::print_summary();
                std::process::exit(exit.code);
            }
        }
        if let Some(argv) = app.restart_argv() {
            return Some((argv, restart_config));
        }
    }
    smelt_perf::perf::print_summary();
    None
}

/// Parse argv with the static [`Args`] surface augmented by every
/// `smelt.cli.register_flag{}` and `smelt.cli.register_command{}` spec
/// declared from `early.lua`. Returns the resolved `Args`, a `name -> value`
/// map for the Lua flags, and the Lua subcommand if one was given; the caller
/// stores the last two on `LuaShared` for `smelt.cli.get` and
/// `smelt.cli.command`.
///
/// `-C` was applied before parsing and is left out of argv. On parse error /
/// `--help` / `--version` clap exits the process via `get_matches_from()` -
/// matching the original `Args::parse()` behavior.
fn parse_with_lua_flags(
    specs: &[tui::FlagSpec],
    commands: &[tui::CommandSpec],
) -> (
    Args,
    std::collections::HashMap<String, tui::FlagValue>,
    Option<tui::CommandArgs>,
) {
    parse_lua_cli(startup::clap_args(std::env::args_os()), specs, commands)
}

/// Parse `argv` with the Lua flags and subcommands. A Lua subcommand whose
/// name a built-in one uses is dropped with a warning, so the built-in
/// always wins.
fn parse_lua_cli(
    argv: Vec<std::ffi::OsString>,
    specs: &[tui::FlagSpec],
    commands: &[tui::CommandSpec],
) -> (
    Args,
    std::collections::HashMap<String, tui::FlagValue>,
    Option<tui::CommandArgs>,
) {
    use clap::CommandFactory;

    let built_in = <Args as CommandFactory>::command();
    let commands: Vec<tui::CommandSpec> = commands
        .iter()
        .filter(|spec| {
            let taken = built_in.find_subcommand(&spec.name).is_some();
            if taken {
                eprintln!(
                    "warning: Lua subcommand `{}` is ignored: smelt already has it",
                    spec.name
                );
            }
            !taken
        })
        .cloned()
        .collect();
    from_lua_matches(
        lua_cli(specs, &commands).get_matches_from(argv),
        specs,
        &commands,
    )
}

fn lua_cli(specs: &[tui::FlagSpec], commands: &[tui::CommandSpec]) -> clap::Command {
    use clap::CommandFactory;

    let mut cmd = <Args as CommandFactory>::command();
    for spec in specs {
        cmd = cmd.arg(spec.arg());
    }
    for spec in commands {
        cmd = cmd.subcommand(spec.clap());
    }
    cmd
}

fn from_lua_matches(
    matches: clap::ArgMatches,
    specs: &[tui::FlagSpec],
    commands: &[tui::CommandSpec],
) -> (
    Args,
    std::collections::HashMap<String, tui::FlagValue>,
    Option<tui::CommandArgs>,
) {
    use clap::FromArgMatches;

    let command = matches.subcommand().and_then(|(name, sub)| {
        let spec = commands.iter().find(|spec| spec.name == name)?;
        Some(spec.read(sub))
    });
    let args = <Args as FromArgMatches>::from_arg_matches(&matches)
        .expect("Args parser must succeed after clap match");

    let values = specs
        .iter()
        .map(|spec| (spec.name.clone(), spec.value(&matches)))
        .collect();
    (args, values, command)
}

/// Sends stderr to a log file while the TUI owns the terminal, so stray
/// output cannot corrupt the display. Dropping it restores the terminal.
struct StderrRedirect {
    #[cfg(unix)]
    saved: Option<i32>,
}

impl StderrRedirect {
    fn start() -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            let path = engine::log::logs_dir().join("stderr.log");
            let Ok(file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
            else {
                return Self { saved: None };
            };
            // SAFETY: fd 2 and the log file are valid open descriptors. The
            // duplicate keeps the terminal reachable for `Drop`.
            let saved = unsafe { libc::dup(2) };
            if saved < 0 {
                return Self { saved: None };
            }
            unsafe {
                libc::dup2(file.as_raw_fd(), 2);
            }
            Self { saved: Some(saved) }
        }
        #[cfg(not(unix))]
        Self {}
    }
}

impl Drop for StderrRedirect {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(saved) = self.saved.take() {
            // SAFETY: `saved` is the descriptor duplicated in `start`.
            unsafe {
                libc::dup2(saved, 2);
                libc::close(saved);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(name: &str) -> tui::CommandSpec {
        tui::CommandSpec {
            name: name.into(),
            description: None,
            args: Some(tui::Operand {
                name: "ARGS".into(),
                description: None,
            }),
            ..Default::default()
        }
    }

    #[test]
    fn lua_subcommand_reads_its_flags_around_its_args() {
        let commands = [tui::CommandSpec {
            flags: vec![tui::FlagSpec {
                name: "regex".into(),
                kind: tui::FlagKind::Boolean,
                default: tui::FlagValue::Boolean(false),
                description: None,
                short: Some('e'),
                long: None,
                value_optional: false,
            }],
            ..command("search")
        }];
        let parse = |argv: &[&str]| {
            let argv = std::iter::once("smelt").chain(argv.iter().copied());
            let (_, _, command) = parse_lua_cli(argv.map(Into::into).collect(), &[], &commands);
            let command = command.expect("a Lua subcommand");
            (command.args, command.flags["regex"].clone())
        };
        let on = tui::FlagValue::Boolean(true);
        let off = tui::FlagValue::Boolean(false);
        assert_eq!(parse(&["search", "foo"]), (vec!["foo".into()], off.clone()));
        assert_eq!(
            parse(&["search", "-e", "fo+"]),
            (vec!["fo+".into()], on.clone())
        );
        assert_eq!(
            parse(&["search", "fo+", "--regex"]),
            (vec!["fo+".into()], on)
        );
        assert_eq!(parse(&["search", "--", "-e"]), (vec!["-e".into()], off));
    }

    #[test]
    fn built_in_subcommand_wins_over_a_lua_one_of_the_same_name() {
        let commands = [command("status"), command("diff")];
        let (args, _, lua) = parse_lua_cli(vec!["smelt".into(), "status".into()], &[], &commands);
        assert!(matches!(args.command, Some(Commands::Status(_))));
        assert_eq!(lua, None);

        let (args, _, lua) = parse_lua_cli(
            vec!["smelt".into(), "diff".into(), "branch".into()],
            &[],
            &commands,
        );
        assert!(args.command.is_none());
        assert_eq!(
            lua,
            Some(tui::CommandArgs {
                name: "diff".into(),
                args: vec!["branch".into()],
                ..Default::default()
            })
        );
    }
}
