//! The `smelt` command line: its flags and subcommands, read from argv
//! together with the flags and subcommands Lua declares in `early.lua`.

use crate::headless::{ColorMode, OutputFormat};
use crate::{status, upgrade};
use smelt_cli::{Command, Flag, Matches, Operand};
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::PathBuf;

/// What a command line starts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LaunchKind {
    /// The view of a session, which runs in a process of its own, or of a Lua
    /// subcommand, in this terminal.
    #[default]
    Window,
    /// A session in the background, which any UI can show.
    Detached,
    /// A session for the UI that starts it.
    Attended,
    /// The answer to one prompt.
    OneShot,
    /// An Agent Client Protocol agent.
    Acp,
    /// A command that prints something and ends.
    Command,
}

impl LaunchKind {
    /// The flags that choose one, by name.
    pub const FLAGS: [(&str, Self); 4] = [
        ("detached", Self::Detached),
        ("attended", Self::Attended),
        ("headless", Self::OneShot),
        ("acp", Self::Acp),
    ];

    pub fn frontend(self) -> smelt_core::FrontendKind {
        match self {
            Self::OneShot | Self::Acp => smelt_core::FrontendKind::Headless,
            Self::Window => smelt_core::FrontendKind::Viewer,
            Self::Command => smelt_core::FrontendKind::Command,
            Self::Detached | Self::Attended => smelt_core::FrontendKind::Session,
        }
    }

    /// Whether it needs a terminal from the start.
    pub fn takes_terminal(self) -> bool {
        self == Self::Window
    }
}

/// The built-in arguments of an agent session or a built-in subcommand.
pub struct Args {
    pub kind: LaunchKind,
    pub command: Option<Commands>,
    pub message: Option<String>,
    pub api_base: Option<String>,
    pub api_key_env: Option<String>,
    pub provider_type: Option<String>,
    pub model: Option<String>,
    pub mode: Option<String>,
    pub mode_cycle: Option<Vec<String>>,
    pub reasoning_effort: Option<String>,
    pub reasoning_cycle: Option<Vec<String>>,
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    pub top_k: Option<u32>,
    pub fast: bool,
    pub no_tool_calling: bool,
    pub system_prompt: Option<String>,
    pub no_system_prompt: bool,
    pub log_level: String,
    /// Flags the user supplied, including Lua flags, before defaults.
    pub explicit_flags: Vec<(String, Option<OsString>)>,
    pub control: bool,
    /// Another machine, as `ssh` knows it, that runs the session.
    pub host: Option<String>,
    /// Show the session beside others, as a part of another program.
    pub preview: bool,
    /// Seconds a detached session may stay without work.
    pub idle_exit: Option<u64>,
    /// What `smelt session start` decides about the session it starts.
    pub origin: smelt_session::SessionOrigin,
    pub ephemeral: bool,
    pub format: OutputFormat,
    pub color: ColorMode,
    pub verbose: bool,
    pub set: Vec<String>,
}

impl Args {
    fn read(matches: Matches, cli: &Command) -> Self {
        let text = |id: &str| matches.value(id).map(str::to_string);
        let list = |id: &str| {
            let values = matches.values(id);
            (!values.is_empty()).then(|| {
                let labels = values.iter().flat_map(|value| value.split(','));
                labels.map(str::to_string).collect()
            })
        };
        let kind = LaunchKind::FLAGS
            .into_iter()
            .find(|(flag, _)| matches.flag(flag))
            .map_or_else(LaunchKind::default, |(_, kind)| kind);
        Self {
            kind,
            command: matches
                .command()
                .and_then(|(name, matches)| Commands::read(name, matches)),
            message: text("message"),
            api_base: text("api-base"),
            api_key_env: text("api-key-env"),
            provider_type: text("type"),
            model: text("model"),
            mode: text("mode"),
            mode_cycle: list("mode-cycle"),
            reasoning_effort: text("reasoning-effort"),
            reasoning_cycle: list("reasoning-cycle"),
            temperature: matches.get("temperature"),
            top_p: matches.get("top-p"),
            top_k: matches.get("top-k"),
            fast: matches.flag("fast"),
            no_tool_calling: matches.flag("no-tool-calling"),
            system_prompt: text("system-prompt"),
            no_system_prompt: matches.flag("no-system-prompt"),
            log_level: text("log-level").unwrap_or_default(),
            control: matches.flag("control"),
            host: text("host"),
            preview: matches.flag("preview"),
            idle_exit: matches.get("idle-exit"),
            origin: smelt_session::SessionOrigin {
                id: text("session-id"),
                started_by: text("started-by"),
            },
            ephemeral: matches.flag("ephemeral"),
            format: match matches.value("format") {
                Some("json") => OutputFormat::Json,
                _ => OutputFormat::Text,
            },
            color: match matches.value("color") {
                Some("always") => ColorMode::Always,
                Some("never") => ColorMode::Never,
                _ => ColorMode::Auto,
            },
            verbose: matches.flag("verbose"),
            set: matches.values("set"),
            explicit_flags: matches.into_explicit_flags(cli),
        }
    }
}

pub enum Commands {
    Auth,
    Config(ConfigCommand),
    Export(ExportCommand),
    Models { json: bool },
    Session(SessionCommand),
    Status(status::StatusArgs),
    Upgrade(upgrade::UpgradeArgs),
}

impl Commands {
    /// The built-in subcommand `name`, or `None` for a Lua one.
    fn read(name: &str, matches: &Matches) -> Option<Self> {
        Some(match name {
            "auth" => Self::Auth,
            "config" => Self::Config(match subcommand(matches) {
                ("default", _) => ConfigCommand::Default,
                _ => ConfigCommand::Check,
            }),
            "export" => Self::Export(match subcommand(matches) {
                ("history", matches) => ExportCommand::History(ExportJsonlArgs::read(matches)),
                (_, matches) => ExportCommand::Requests(ExportJsonlArgs::read(matches)),
            }),
            "models" => Self::Models {
                json: matches.flag("json"),
            },
            "session" => Self::Session(match subcommand(matches) {
                ("complete", _) => SessionCommand::Complete,
                ("doctor", matches) => SessionCommand::Doctor(SessionDoctorArgs {
                    session: matches.value("session").map(str::to_string),
                    json: matches.flag("json"),
                }),
                ("backup", matches) => SessionCommand::Backup(SessionBackupArgs {
                    output: matches.path("output").expect("`output` is required"),
                }),
                _ => SessionCommand::Live,
            }),
            "control" => Self::Session(SessionCommand::Live),
            "status" => Self::Status(status::StatusArgs::read(matches)),
            "upgrade" => Self::Upgrade(upgrade::UpgradeArgs::read(matches)),
            _ => return None,
        })
    }
}

/// The subcommand of a command that requires one.
fn subcommand(matches: &Matches) -> (&str, &Matches) {
    matches.command().expect("the parser requires a subcommand")
}

pub enum ConfigCommand {
    /// Print the default init.lua template to stdout.
    Default,
    /// Load the config without starting a session.
    Check,
}

pub enum ExportCommand {
    History(ExportJsonlArgs),
    Requests(ExportJsonlArgs),
}

pub struct ExportJsonlArgs {
    pub session: String,
    pub output: Option<PathBuf>,
}

impl ExportJsonlArgs {
    fn read(matches: &Matches) -> Self {
        Self {
            session: matches.value("session").unwrap_or_default().to_string(),
            output: matches.path("output"),
        }
    }
}

pub enum SessionCommand {
    Live,
    Complete,
    Doctor(SessionDoctorArgs),
    Backup(SessionBackupArgs),
}

pub struct SessionDoctorArgs {
    pub session: Option<String>,
    pub json: bool,
}

pub struct SessionBackupArgs {
    pub output: PathBuf,
}

/// The built-in command line, without what Lua declares.
pub fn command() -> Command {
    Command::new("smelt")
        .about("Coding agent TUI")
        .version(
            crate::build::INFO.display,
            "Print the smelt build identity (same as `/version`)",
        )
        .exclusive_commands()
        // `startup::prepare_launch` applies the launch flags and
        // `startup::cli_args` removes them before argv is parsed, so they
        // are declared, globally, only for `--help`.
        .flag(
            Flag::new("cwd")
                .short('C')
                .value("PATH")
                .path()
                .global()
                .help("Run as if smelt was started in PATH"),
        )
        .flag(
            Flag::new("config")
                .value("PATH")
                .path()
                .global()
                .help("Load the user config from PATH: a directory like ~/.config/smelt, or one Lua file"),
        )
        .flag(
            Flag::new("clean")
                .global()
                .help("Load no user config and no project .smelt/ config"),
        )
        .flag(
            Flag::new("lua")
                .value("CODE")
                .multiple()
                .global()
                .help("Run Lua CODE after all config loads (repeatable)"),
        )
        .operand(
            Operand::new("message", "MESSAGE")
                .help("Initial message to send (auto-submits on startup)"),
        )
        .flag(
            Flag::new("prompt-file")
                .value("PATH")
                .path()
                .help("Read the initial message from a UTF-8 file (auto-submits on startup)"),
        )
        .flag(
            Flag::new("worktree")
                .short('w')
                .optional_value("NAME", "")
                .help("Start in a managed git worktree, optionally named NAME"),
        )
        .flag(
            Flag::new("api-base")
                .value("URL")
                .help("API base URL (overrides config)"),
        )
        .flag(
            Flag::new("api-key-env")
                .value("VAR")
                .help("Env var holding the API key"),
        )
        .flag(Flag::new("type").value("TYPE").help(
            "Provider type: openai-compatible, openai, codex, anthropic-compatible, anthropic, claude-code, copilot, kimi-code",
        ))
        .flag(
            Flag::new("model")
                .short('m')
                .value("MODEL")
                .help("Model key from `smelt models`"),
        )
        .flag(
            Flag::new("mode")
                .value("MODE")
                .help("Initial agent mode (registered by Lua)"),
        )
        .flag(
            Flag::new("mode-cycle")
                .value("MODES")
                .multiple()
                .help("Modes available for cycling (comma-separated labels)"),
        )
        .flag(Flag::new("reasoning-effort").value("EFFORT").help(
            "Starting reasoning effort (known: off/low/medium/high/xhigh/max/ultra; provider-defined labels accepted)",
        ))
        .flag(
            Flag::new("reasoning-cycle")
                .value("LEVELS")
                .multiple()
                .help("Reasoning effort levels for cycling (comma-separated known or provider-defined labels)"),
        )
        .flag(
            Flag::new("temperature")
                .value("TEMP")
                .parsed::<f64>()
                .help("Sampling temperature"),
        )
        .flag(
            Flag::new("top-p")
                .value("VALUE")
                .parsed::<f64>()
                .help("Top-p (nucleus) sampling"),
        )
        .flag(
            Flag::new("top-k")
                .value("VALUE")
                .parsed::<u32>()
                .help("Top-k sampling"),
        )
        .flag(Flag::new("fast").help("Request accelerated inference when supported"))
        .flag(Flag::new("no-tool-calling").help("Disable tool calling (model becomes chat-only)"))
        .flag(Flag::new("system-prompt").value("PROMPT").help(
            "Override the agent system prompt (string or file path); claude-code keeps host additions",
        ))
        .flag(Flag::new("no-system-prompt").help(
            "Disable the agent system prompt and AGENTS.md instructions; claude-code keeps host additions",
        ))
        .flag(
            Flag::new("log-level")
                .value("LEVEL")
                .default_value("info")
                .help("Log level: debug, info, warn, error"),
        )
        .flag(Flag::new("bench").help("Print performance timing summary on exit"))
        .flag(
            Flag::new("headless")
                .help("Answer one prompt without a terminal UI, then exit"),
        )
        .flag(Flag::new("detached").help(
            "Run the session without a terminal, for a UI that shows it with --resume; `smelt session start` does this in the background",
        ))
        .flag(
            Flag::new("attended")
                .help("Run the session for the smelt that shows it")
                .hidden(),
        )
        .flag(Flag::new("control").help("Accept local control"))
        .flag(
            Flag::new("host")
                .value("DESTINATION")
                .help("Run the session on another machine, reached with ssh, and show it here"),
        )
        .flag(Flag::new("preview").help(
            "With --resume, show a running session without counting as its terminal until you focus it",
        ))
        .flag(
            Flag::new("idle-exit")
                .value("SECONDS")
                .parsed::<std::num::NonZeroU64>()
                .help("End a detached session after this long without work and without a UI that shows it"),
        )
        .flag(
            Flag::new("session-id")
                .value("ID")
                .help("ID of the session, which continues if it was started before. A preview waits for it to start")
                .hidden(),
        )
        .flag(
            Flag::new("started-by")
                .value("ID")
                .help("The session that starts this one")
                .hidden(),
        )
        .flag(Flag::new("acp").help(
            "Run smelt as an Agent Client Protocol agent over stdio",
        ))
        .flag(Flag::new("ephemeral").help("Do not save this session or show it in resume lists"))
        .flag(
            Flag::new("format")
                .value("FORMAT")
                .choices(&["text", "json"])
                .default_value("text")
                .help("Headless output format"),
        )
        .flag(
            Flag::new("color")
                .value("WHEN")
                .choices(&["auto", "always", "never"])
                .default_value("auto")
                .help("Color output"),
        )
        .flag(Flag::new("verbose").help("Show tool output in headless mode"))
        .flag(
            Flag::new("set")
                .value("KEY=VALUE")
                .multiple()
                .help("Override a config setting (e.g. --set vim=true)"),
        )
        .conflict("prompt-file", "message")
        .conflict("system-prompt", "no-system-prompt")
        .conflict("acp", "headless")
        .conflict("control", "acp")
        .conflict("control", "headless")
        .conflict("detached", "headless")
        .conflict("detached", "acp")
        .conflict("detached", "attended")
        .conflicts_with(
            "host",
            &["detached", "headless", "acp", "control", "ephemeral", "worktree"],
        )
        .conflicts_with(
            "preview",
            &[
                "host",
                "detached",
                "headless",
                "acp",
                "control",
                "ephemeral",
                "worktree",
                "message",
                "prompt-file",
            ],
        )
        .requires("idle-exit", "detached")
        .requires("started-by", "detached")
        .conflict("idle-exit", "ephemeral")
        .conflict("detached", "format")
        .conflict("acp", "message")
        .conflict("acp", "prompt-file")
        .conflict("acp", "format")
        .command(Command::new("auth").about(
            "Manage provider authentication (add providers, Codex, Copilot, or Kimi Code login/logout)",
        ))
        .command(
            Command::new("config")
                .about("Print configuration templates")
                .command_required()
                .command(
                    Command::new("default").about("Print the default init.lua template to stdout"),
                )
                .command(Command::new("check").about(
                    "Load your config without starting a session; exit 1 with the error if it fails",
                )),
        )
        .command(
            Command::new("export")
                .about("Export canonical session data as JSONL")
                .command_required()
                .command(export_jsonl("history", "Export semantic history rows as JSONL"))
                .command(export_jsonl(
                    "requests",
                    "Export request audit entries as JSONL",
                )),
        )
        .command(
            Command::new("models")
                .about("List configured model keys for --model")
                .flag(Flag::new("json").help("Include capabilities, reasoning efforts and pricing as JSON")),
        )
        .command(
            crate::control::session_commands(Command::new("session"))
                .about("Control live sessions and maintain session storage")
                .command_required()
                .command(
                    Command::new("complete")
                        .about("Mark the current session complete after its turn succeeds"),
                )
                .command(
                    Command::new("doctor")
                        .about("Check database integrity and storage sizes without changing data")
                        .operand(
                            Operand::new("session", "SESSION")
                                .help("Session id or unique prefix whose row counts to include"),
                        )
                        .flag(Flag::new("json").help("Print machine-readable JSON")),
                )
                .command(
                    Command::new("backup")
                        .about("Copy every saved session into a new consistent database file")
                        .operand(
                            Operand::new("output", "OUTPUT")
                                .required()
                                .path()
                                .help("New backup database path; existing files are never overwritten"),
                        ),
                ),
        )
        .command(crate::control::command())
        .command(status::command())
        .command(upgrade::command())
}

fn export_jsonl(name: &str, about: &str) -> Command {
    Command::new(name)
        .about(about)
        .operand(
            Operand::new("session", "SESSION")
                .required()
                .help("Session id or unique prefix to export"),
        )
        .flag(
            Flag::new("output")
                .short('o')
                .value("PATH")
                .path()
                .help("Output file path. Defaults to stdout"),
        )
}

/// What argv gives smelt: the built-in arguments, the value of each Lua
/// flag by name, and the Lua subcommand it names.
pub type Parsed = (
    Args,
    HashMap<String, smelt_core::lua::FlagValue>,
    Option<smelt_core::lua::CommandArgs>,
);

/// Read `argv`, after the program name and without the launch flags, with
/// the Lua `flags` and `commands` next to the built-in ones. A Lua
/// subcommand whose name a built-in one uses is dropped with a warning, so
/// the built-in always wins.
pub fn parse(
    argv: Vec<OsString>,
    flags: &[smelt_core::lua::FlagSpec],
    commands: &[smelt_core::lua::CommandSpec],
) -> Result<Parsed, smelt_cli::Error> {
    let mut cli = command();
    let commands: Vec<&smelt_core::lua::CommandSpec> = commands
        .iter()
        .filter(|spec| {
            let taken = cli.find_command(&spec.name).is_some();
            if taken {
                eprintln!(
                    "warning: Lua subcommand `{}` is ignored: smelt already has it",
                    spec.name
                );
            }
            !taken
        })
        .collect();
    for spec in flags {
        cli = cli.flag(spec.flag());
    }
    for spec in &commands {
        cli = cli.command(spec.command());
    }
    let matches = cli.parse(argv)?;
    let command = matches.command().and_then(|(name, matches)| {
        let spec = commands.iter().find(|spec| spec.name == name)?;
        Some(spec.read(matches))
    });
    let mut values: HashMap<_, _> = flags
        .iter()
        .map(|spec| (spec.name.clone(), spec.value(&matches)))
        .collect();
    let mut args = Args::read(matches, &cli);
    // A preview asks for the session by its address and never starts it there.
    let resumed = values.get_mut(RESUME_FLAG).filter(|_| !args.preview);
    if let Some(smelt_core::lua::FlagValue::String(session)) = resumed {
        // The address of a session names its machine too.
        if let Some((host, id)) = session.rsplit_once('/') {
            let host = match args.host.take() {
                Some(near) => format!("{near}/{host}"),
                None => host.to_owned(),
            };
            args.host = Some(host);
            *session = id.to_owned();
        }
    }
    Ok((args, values, command))
}

/// The Lua flag that opens a saved session at launch.
pub const RESUME_FLAG: &str = "resume";

#[cfg(test)]
mod tests {
    use super::*;

    fn command(name: &str) -> smelt_core::lua::CommandSpec {
        smelt_core::lua::CommandSpec {
            name: name.into(),
            description: None,
            args: Some(smelt_core::lua::Operand {
                name: "ARGS".into(),
                description: None,
            }),
            ..Default::default()
        }
    }

    fn argv(words: &[&str]) -> Vec<OsString> {
        words.iter().map(Into::into).collect()
    }

    #[test]
    fn persistent_control_uses_neither_acp_nor_the_one_shot_output_sink() {
        for words in [
            &["--acp", "--control"][..],
            &["--control", "--headless", "--format", "json"],
        ] {
            assert!(super::command().parse(argv(words)).is_err(), "{words:?}");
        }
    }

    #[test]
    fn lua_subcommand_reads_its_flags_around_its_args() {
        let commands = [smelt_core::lua::CommandSpec {
            flags: vec![smelt_core::lua::FlagSpec {
                name: "regex".into(),
                kind: smelt_core::lua::FlagKind::Boolean,
                default: smelt_core::lua::FlagValue::Boolean(false),
                description: None,
                short: Some('e'),
                long: None,
                value_optional: false,
            }],
            ..command("search")
        }];
        let parse = |words: &[&str]| {
            let (_, _, command) = parse(argv(words), &[], &commands).unwrap();
            let command = command.expect("a Lua subcommand");
            (command.args, command.flags["regex"].clone())
        };
        let on = smelt_core::lua::FlagValue::Boolean(true);
        let off = smelt_core::lua::FlagValue::Boolean(false);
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
        let (args, _, lua) = parse(argv(&["status"]), &[], &commands).unwrap();
        assert!(matches!(args.command, Some(Commands::Status(_))));
        assert_eq!(lua, None);

        let (args, _, lua) = parse(argv(&["diff", "branch"]), &[], &commands).unwrap();
        assert!(args.command.is_none());
        assert_eq!(
            lua,
            Some(smelt_core::lua::CommandArgs {
                name: "diff".into(),
                args: vec!["branch".into()],
                ..Default::default()
            })
        );
    }

    #[test]
    fn lua_flags_read_their_values_or_defaults() {
        let flags = [smelt_core::lua::FlagSpec {
            name: "resume".into(),
            kind: smelt_core::lua::FlagKind::String,
            default: smelt_core::lua::FlagValue::None,
            description: None,
            short: Some('r'),
            long: None,
            value_optional: true,
        }];
        let resume = |words: &[&str]| {
            let (args, values, _) = parse(argv(words), &flags, &[]).unwrap();
            (values["resume"].clone(), args.message)
        };
        assert_eq!(resume(&[]), (smelt_core::lua::FlagValue::None, None));
        assert_eq!(
            resume(&["-r"]),
            (smelt_core::lua::FlagValue::String(String::new()), None)
        );
        assert_eq!(
            resume(&["-r", "abc", "hi"]),
            (
                smelt_core::lua::FlagValue::String("abc".into()),
                Some("hi".into())
            )
        );
        assert_eq!(
            resume(&["--resume", "--headless", "hi"]),
            (
                smelt_core::lua::FlagValue::String(String::new()),
                Some("hi".into())
            )
        );
    }

    #[test]
    fn built_in_arguments_read_lists_numbers_and_choices() {
        let (args, _, _) = parse(
            argv(&[
                "--mode-cycle",
                "read,plan",
                "--mode-cycle=write",
                "--top-k",
                "40",
                "--temperature=0.5",
                "--format",
                "json",
                "--headless",
                "hi",
            ]),
            &[],
            &[],
        )
        .unwrap();
        assert_eq!(args.mode_cycle.unwrap(), ["read", "plan", "write"]);
        assert_eq!((args.top_k, args.temperature), (Some(40), Some(0.5)));
        assert_eq!(args.format, OutputFormat::Json);
        assert_eq!(args.color, ColorMode::Auto);
        assert_eq!(args.log_level, "info");
        assert!(args.reasoning_cycle.is_none());

        for words in [
            &["--acp", "--format", "text"][..],
            &["--prompt-file", "p", "hi"],
            &["--prompt-file", "p", "auth"],
            &["--top-k", "-1"],
            &["--color", "sometimes"],
            &["config"],
        ] {
            let error = parse(argv(words), &[], &[]).err();
            assert_eq!(
                error.map(|error| error.kind()),
                Some(smelt_cli::ErrorKind::Invalid),
                "{words:?}"
            );
        }
    }
}
