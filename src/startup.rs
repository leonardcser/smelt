use crate::cli::{Args, LaunchKind};
use protocol::{AgentMode, ReasoningEffort};
use smelt_control::Host;
use smelt_core::prompt_inputs::SystemPrompt;
use smelt_core::sessions;
use smelt_lifecycle::startup::StartupInputs;
use std::path::Path;

/// What startup learns from argv before Lua runs or argv is parsed.
pub struct Launch {
    pub cwd: std::path::PathBuf,
    /// The `--prompt-file` contents. Read errors surface after the full CLI parse.
    pub initial_message: Result<Option<String>, String>,
    /// The directory `-C` names on the machine that `--host` does.
    pub host_cwd: Option<std::path::PathBuf>,
    pub kind: LaunchKind,
    /// The user config `--config` or `--clean` selects.
    pub config: smelt_paths::UserConfig,
    /// The `--lua` snippets, in order.
    pub lua: Vec<String>,
}

impl Launch {
    /// This machine, where sessions start with the same config.
    pub fn host(&self, exe: Option<&std::path::Path>) -> Host {
        let config = sessions::config_args(&self.config, &self.lua);
        sessions::here(&smelt_paths::state_dir(), exe, config)
    }
}

pub fn prepare_launch<I, S>(args: I, mut cwd: std::path::PathBuf) -> Launch
where
    I: IntoIterator<Item = S>,
    S: Into<std::ffi::OsString>,
{
    let bootstrap = scan_bootstrap_args(args);
    // A relative `--config` names a path from where smelt was started.
    let config = user_config(bootstrap.config.as_deref(), bootstrap.clean);
    let mut host_cwd = bootstrap.cwd;
    if !bootstrap.host {
        if let Some(dir) = host_cwd.take() {
            enter_startup_cwd(&mut cwd, &dir);
        }
    }
    let prompt = bootstrap
        .prompt_file
        .map(|path| {
            let path = cwd.join(path);
            std::fs::read_to_string(&path)
                .map_err(|error| format!("failed to read prompt file {}: {error}", path.display()))
        })
        .transpose();
    // Defer read errors until after the full CLI parse, but do not create a worktree.
    if prompt.is_ok() {
        if let Some(ref requested) = bootstrap.worktree {
            enter_startup_worktree(&mut cwd, requested, bootstrap.worktree_root.as_deref());
        }
    }
    Launch {
        cwd,
        initial_message: prompt,
        host_cwd,
        kind: bootstrap.kind,
        config,
        lua: bootstrap.lua,
    }
}

fn user_config(path: Option<&std::path::Path>, clean: bool) -> smelt_paths::UserConfig {
    match (path, clean) {
        (Some(_), true) => {
            eprintln!("error: --config and --clean cannot be used together");
            std::process::exit(2);
        }
        (Some(path), false) if !path.exists() => {
            eprintln!(
                "error: --config {}: no such file or directory",
                path.display()
            );
            std::process::exit(1);
        }
        (Some(path), false) => smelt_paths::UserConfig::from_path(path),
        (None, true) => smelt_paths::UserConfig::Clean,
        (None, false) => smelt_paths::UserConfig::default(),
    }
}

fn enter_startup_cwd(cwd: &mut std::path::PathBuf, dir: &std::path::Path) {
    let target = cwd.join(dir);
    if let Err(e) = std::env::set_current_dir(&target) {
        eprintln!("error: -C {}: {e}", target.display());
        std::process::exit(1);
    }
    *cwd = std::env::current_dir().unwrap_or(target);
}

fn enter_startup_worktree(cwd: &mut std::path::PathBuf, requested: &str, root: Option<&str>) {
    let requested = requested.trim();
    let root = root.map(std::path::PathBuf::from);
    let spec = smelt_worktree::WorktreeSpec {
        name: (!requested.is_empty()).then_some(requested),
        base: None,
        root: root.as_deref(),
    };
    match smelt_worktree::enter_or_create(cwd, spec) {
        Ok(info) => {
            if let Err(e) = std::env::set_current_dir(&info.path) {
                eprintln!(
                    "error: failed to enter worktree {}: {e}",
                    info.path.display()
                );
                std::process::exit(1);
            }
            *cwd = std::env::current_dir().unwrap_or(info.path);
        }
        Err(e) => {
            eprintln!("error: --worktree: {e}");
            std::process::exit(1);
        }
    }
}

/// Argv for the full CLI parse, without the launch flags that
/// [`prepare_launch`] already applied. A subcommand must come before any
/// other argument, so dropping them lets them come before or after one.
pub fn cli_args<I, S>(args: I) -> Vec<std::ffi::OsString>
where
    I: IntoIterator<Item = S>,
    S: Into<std::ffi::OsString>,
{
    let mut out = Vec::new();
    let mut iter = args.into_iter().map(Into::into);
    while let Some(arg) = next_cli_arg(&mut iter) {
        if arg == "--" {
            out.push(arg);
            out.extend(iter);
            break;
        }
        out.push(arg);
    }
    out
}

/// Skip launch options without looking ahead into a subcommand's operands.
pub fn next_cli_arg(
    iter: &mut impl Iterator<Item = std::ffi::OsString>,
) -> Option<std::ffi::OsString> {
    loop {
        let arg = iter.next()?;
        match launch_flag(&arg) {
            None => return Some(arg),
            Some(LaunchArg::Bare(_) | LaunchArg::Attached(..)) => {}
            // Without a value, let the parser report it missing.
            Some(LaunchArg::Separate(_)) => {
                if iter.next().is_none() {
                    return Some(arg);
                }
            }
        }
    }
}

/// A flag that [`prepare_launch`] applies before any config loads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LaunchFlag {
    /// `-C`/`--cwd <path>`
    Cwd,
    /// `--config <path>`
    Config,
    /// `--clean`
    Clean,
    /// `--lua <code>`
    Lua,
}

/// How an argument spells a [`LaunchFlag`].
enum LaunchArg {
    /// A flag without a value.
    Bare(LaunchFlag),
    /// The value is the next argument.
    Separate(LaunchFlag),
    /// `--flag=<value>`, or `-C<path>` and `-C=<path>`.
    Attached(LaunchFlag, std::ffi::OsString),
}

fn launch_flag(arg: &std::ffi::OsStr) -> Option<LaunchArg> {
    const VALUED: [(&str, LaunchFlag); 4] = [
        ("-C", LaunchFlag::Cwd),
        ("--cwd", LaunchFlag::Cwd),
        ("--config", LaunchFlag::Config),
        ("--lua", LaunchFlag::Lua),
    ];
    if arg == "--clean" {
        return Some(LaunchArg::Bare(LaunchFlag::Clean));
    }
    for (name, flag) in VALUED {
        if arg == name {
            return Some(LaunchArg::Separate(flag));
        }
        let Some(rest) = strip_os_prefix(arg, name) else {
            continue;
        };
        if let Some(value) = strip_os_prefix(rest, "=") {
            return Some(LaunchArg::Attached(flag, value.into()));
        }
        if name == "-C" {
            return Some(LaunchArg::Attached(flag, rest.into()));
        }
    }
    None
}

fn strip_os_prefix<'a>(arg: &'a std::ffi::OsStr, prefix: &str) -> Option<&'a std::ffi::OsStr> {
    let value = arg.as_encoded_bytes().strip_prefix(prefix.as_bytes())?;
    // SAFETY: Splitting after an ASCII prefix preserves OsStr's encoded boundaries.
    Some(unsafe { std::ffi::OsStr::from_encoded_bytes_unchecked(value) })
}

#[derive(Debug, Default, PartialEq, Eq)]
struct BootstrapArgs {
    cwd: Option<std::path::PathBuf>,
    worktree: Option<String>,
    worktree_root: Option<String>,
    prompt_file: Option<std::path::PathBuf>,
    kind: LaunchKind,
    /// Another machine is meant, so `cwd` is a directory there.
    host: bool,
    config: Option<std::path::PathBuf>,
    clean: bool,
    lua: Vec<String>,
}

/// Early scans must leave everything after `--` to the operand parser.
pub fn option_args(
    args: impl Iterator<Item = std::ffi::OsString>,
) -> impl Iterator<Item = std::ffi::OsString> {
    args.skip(1).take_while(|arg| arg != "--")
}

/// Whether `args`, without the program name, name a built-in subcommand. Lua
/// adds others later, which show a view.
fn names_command(mut args: impl Iterator<Item = std::ffi::OsString>) -> bool {
    next_cli_arg(&mut args).is_some_and(|name| {
        name.to_str().is_some_and(|name| {
            matches!(name, "help" | "lsp-daemon")
                || crate::cli::command().find_command(name).is_some()
        })
    })
}

fn scan_bootstrap_args<I, S>(args: I) -> BootstrapArgs
where
    I: IntoIterator<Item = S>,
    S: Into<std::ffi::OsString>,
{
    let args: Vec<std::ffi::OsString> = args.into_iter().map(Into::into).collect();
    let mut kind = match names_command(args.iter().skip(1).cloned()) {
        true => LaunchKind::Command,
        false => LaunchKind::Window,
    };
    let mut cwd = None;
    let mut worktree = None;
    let mut worktree_root = None;
    let mut prompt_file = None;
    let mut host = false;
    let mut config = None;
    let mut clean = false;
    let mut lua = Vec::new();
    let mut iter = option_args(args.into_iter()).peekable();
    while let Some(arg) = iter.next() {
        let s = arg.to_string_lossy();
        if matches!(s.as_ref(), "--help" | "-h" | "--version" | "-v") {
            return BootstrapArgs {
                kind: LaunchKind::Command,
                ..Default::default()
            };
        }
        if let Some((_, chosen)) = LaunchKind::FLAGS
            .into_iter()
            .find(|(flag, _)| s.strip_prefix("--") == Some(*flag))
        {
            if kind != LaunchKind::Command {
                kind = chosen;
            }
            continue;
        }
        if s == "--host" || s.starts_with("--host=") {
            host = true;
            if kind != LaunchKind::Command {
                kind = LaunchKind::RemoteWindow;
            }
            continue;
        }
        // The address of a session names its machine too.
        let resumed = match s.as_ref() {
            "--resume" | "-r" => iter.peek().map(|next| next.to_string_lossy()),
            _ => {
                let attached = s.strip_prefix("--resume=").or(s.strip_prefix("-r"));
                attached.map(Into::into)
            }
        };
        if resumed.is_some_and(|id| !id.starts_with('-') && id.contains('/')) {
            host = true;
            if kind == LaunchKind::Window {
                kind = LaunchKind::RemoteWindow;
            }
            continue;
        }
        if s == "--prompt-file" {
            let Some(path) = iter.next() else {
                return BootstrapArgs::default();
            };
            if path.to_string_lossy().starts_with('-') && path != "-" {
                return BootstrapArgs::default();
            }
            prompt_file = Some(std::path::PathBuf::from(path));
            continue;
        }
        if let Some(value) = strip_os_prefix(&arg, "--prompt-file=") {
            prompt_file = Some(value.into());
            continue;
        }
        if let Some(launch) = launch_flag(&arg) {
            let (flag, value) = match launch {
                LaunchArg::Bare(flag) => (flag, None),
                LaunchArg::Attached(flag, value) => (flag, Some(value)),
                LaunchArg::Separate(flag) => match iter.next() {
                    Some(value) => (flag, Some(value)),
                    None => return BootstrapArgs::default(),
                },
            };
            match (flag, value) {
                (LaunchFlag::Clean, _) => clean = true,
                (LaunchFlag::Cwd, Some(path)) => cwd = Some(path.into()),
                (LaunchFlag::Config, Some(path)) => config = Some(path.into()),
                (LaunchFlag::Lua, Some(code)) => lua.push(code.to_string_lossy().into_owned()),
                (_, None) => {}
            }
            continue;
        }
        if s == "--set" {
            if let Some(next) = iter.next() {
                let next = next.to_string_lossy();
                if let Some(value) = next.strip_prefix("worktree_root=") {
                    worktree_root = Some(value.to_string());
                }
            }
            continue;
        }
        if let Some(value) = s.strip_prefix("--set=worktree_root=") {
            worktree_root = Some(value.to_string());
            continue;
        }
        if s == "--worktree" || s == "-w" {
            let value = iter
                .peek()
                .and_then(|next| {
                    let next = next.to_string_lossy();
                    (!next.starts_with('-')).then(|| next.to_string())
                })
                .unwrap_or_default();
            if worktree.is_none() {
                worktree = Some(value);
            }
            continue;
        }
        if let Some(value) = s.strip_prefix("--worktree=") {
            if worktree.is_none() {
                worktree = Some(value.to_string());
            }
            continue;
        }
        if let Some(value) = s.strip_prefix("-w") {
            if !value.is_empty() && worktree.is_none() {
                worktree = Some(value.to_string());
            }
        }
    }
    BootstrapArgs {
        cwd,
        worktree,
        worktree_root,
        prompt_file,
        kind,
        host,
        config,
        clean,
        lua,
    }
}

/// Parses the startup policy without the declarations of the Lua config. They
/// are resolved against it once it loaded and declared its models and modes.
pub fn parse(args: &Args, env: &smelt_core::env::RuntimeEnv) -> StartupInputs {
    let mut settings = std::collections::HashMap::new();
    for pair in &args.set {
        let Some((key, value)) = pair.split_once('=') else {
            eprintln!("error: --set requires KEY=VALUE format, got '{pair}'");
            std::process::exit(1);
        };
        let parsed = match smelt_core::config::setting_kind(key) {
            Some(smelt_core::config::SettingKind::Bool) => match value {
                "true" => smelt_core::config::SettingValue::Bool(true),
                "false" => smelt_core::config::SettingValue::Bool(false),
                _ => {
                    eprintln!("error: --set {pair}: invalid bool value '{value}' for {key}");
                    std::process::exit(1);
                }
            },
            Some(smelt_core::config::SettingKind::Number) => match value.parse::<f64>() {
                Ok(number) if number.is_finite() => {
                    smelt_core::config::SettingValue::Number(number)
                }
                _ => {
                    eprintln!("error: --set {pair}: invalid number '{value}' for {key}");
                    std::process::exit(1);
                }
            },
            Some(smelt_core::config::SettingKind::String) => {
                smelt_core::config::SettingValue::String(value.to_string())
            }
            None => {
                eprintln!("error: --set {pair}: unknown setting '{key}'");
                std::process::exit(1);
            }
        };
        let mut validation = smelt_core::config::ResolvedSettings::default();
        if let Err(error) = validation.set(key, &parsed) {
            eprintln!("error: --set {pair}: {error}");
            std::process::exit(1);
        }
        settings.insert(key.to_string(), parsed);
    }
    if args.control {
        settings.insert(
            "control".to_string(),
            smelt_core::config::SettingValue::Bool(true),
        );
    }
    if args.kind == LaunchKind::OneShot {
        settings.insert(
            "unattended".to_string(),
            smelt_core::config::SettingValue::Bool(true),
        );
    }
    if args.fast {
        settings.insert(
            "fast_mode".to_string(),
            smelt_core::config::SettingValue::Bool(true),
        );
    }

    let parse_mode = |value: &str| {
        AgentMode::parse(value).unwrap_or_else(|| {
            eprintln!("warning: invalid mode '{value}', defaulting to read");
            AgentMode::read()
        })
    };
    let mode = args.mode.as_deref().map(parse_mode);
    let mode_cycle = args
        .mode_cycle
        .as_deref()
        .map(AgentMode::parse_list)
        .filter(|cycle| !cycle.is_empty());
    let reasoning_effort = args.reasoning_effort.as_deref().map(|value| {
        ReasoningEffort::parse(value).unwrap_or_else(|| {
            eprintln!("warning: invalid reasoning effort '{value}', defaulting to off");
            ReasoningEffort::Off
        })
    });
    let reasoning_cycle = args
        .reasoning_cycle
        .as_deref()
        .map(ReasoningEffort::parse_list)
        .filter(|cycle| !cycle.is_empty());
    let request_audit_env = std::env::var("SMELT_REQUEST_AUDIT").ok().map(|value| {
        protocol::RequestAuditMode::parse(&value).unwrap_or_else(|| {
            eprintln!("warning: invalid request audit mode {value:?}, defaulting to summary");
            protocol::RequestAuditMode::Summary
        })
    });
    let startup_overrides = smelt_core::StartupOverrides {
        model: args.model.clone(),
        api_base: args.api_base.clone(),
        api_key_env: args.api_key_env.clone(),
        provider_type: args.provider_type.clone(),
        mode,
        mode_cycle,
        reasoning_effort,
        reasoning_cycle,
        model_config: protocol::ModelConfigOverrides {
            temperature: args.temperature,
            top_p: args.top_p,
            top_k: args.top_k,
            tool_calling: args.no_tool_calling.then_some(false),
            ..Default::default()
        },
        settings,
        request_audit_env,
    };

    let recent = smelt_core::state::RecentStore::from_env(env).load();
    let selections = smelt_core::RuntimeSelections {
        model: recent.selected_model.clone(),
        model_source: smelt_core::ModelSelectionSource::Remembered,
        // What the user chose last in a window says nothing about how much a
        // session nobody watches may do.
        mode: (args.kind != LaunchKind::Detached)
            .then(|| recent.mode())
            .flatten(),
        reasoning_effort: recent.reasoning_effort,
    };

    StartupInputs {
        overrides: startup_overrides,
        selections,
    }
}

/// The system prompt that the command line asks for. A path is relative to
/// `cwd`.
pub fn system_prompt(args: &Args, cwd: &Path) -> SystemPrompt {
    if args.no_system_prompt {
        return SystemPrompt::Empty;
    }
    let Some(prompt) = &args.system_prompt else {
        return SystemPrompt::Builtin;
    };
    let path = cwd.join(prompt);
    match path.is_file() {
        true => SystemPrompt::File(path),
        false => SystemPrompt::Text(prompt.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smelt_lifecycle::startup::resolve;

    fn bootstrap(args: &[&str]) -> BootstrapArgs {
        scan_bootstrap_args(args.iter().copied())
    }

    /// Parse argv, program name included, as smelt does after the launch.
    fn cli(
        argv: &[&str],
        commands: &[smelt_core::lua::CommandSpec],
    ) -> (Args, Option<smelt_core::lua::CommandArgs>) {
        let argv = cli_args(argv.iter().skip(1).copied());
        // The bundled Lua registers it.
        let resume = smelt_core::lua::FlagSpec {
            name: crate::cli::RESUME_FLAG.into(),
            kind: smelt_core::lua::FlagKind::String,
            default: smelt_core::lua::FlagValue::None,
            description: None,
            short: Some('r'),
            long: None,
            value_optional: true,
        };
        let (args, _, command) = crate::cli::parse(argv, &[resume], commands).unwrap();
        (args, command)
    }

    #[test]
    fn fast_flag_enables_startup_fast_mode() {
        let (args, _) = cli(&["smelt", "--fast", "--set", "fast_mode=false"], &[]);
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let env = smelt_core::env::RuntimeEnv::scripted(
            1,
            root.clone(),
            root.clone(),
            root.clone(),
            root.clone(),
            root.clone(),
            root.clone(),
            root,
            std::num::NonZeroUsize::new(1).unwrap(),
        );

        let inputs = parse(&args, &env);
        let resolved = resolve(&inputs, smelt_core::config::Config::default(), &[]).unwrap();

        assert!(resolved.runtime.settings.fast_mode);
        assert_eq!(
            resolved.overrides.settings.get("fast_mode"),
            Some(&smelt_core::config::SettingValue::Bool(true))
        );
    }

    #[test]
    fn bootstrap_args_choose_the_launch_kind_like_the_parser() {
        for argv in [
            &["smelt", "--headless", "hi"][..],
            &["smelt", "hi", "--headless"],
            &["smelt", "-C", "/tmp", "--headless", "hi"],
            &["smelt", "--headless", "--", "--headless"],
            &["smelt", "--headless", "--", "--help"],
            &["smelt", "--headless", "--", "-v"],
            &["smelt", "--", "--headless"],
            &["smelt", "hi"],
            &["smelt", "--acp"],
            &["smelt", "--control"],
            &["smelt", "--detached", "--control"],
            &["smelt", "--resume"],
            &["smelt", "--resume", "abc"],
            &["smelt", "--host", "box"],
            &["smelt", "--host=box", "--resume", "abc"],
            &["smelt", "--resume", "box/abc"],
            &["smelt", "--resume=box/abc"],
            &["smelt", "-r", "box/abc"],
            &["smelt", "-rbox/abc"],
        ] {
            let (args, _) = cli(argv, &[]);
            let scanned = bootstrap(argv);
            assert_eq!(scanned.kind, args.kind, "{argv:?}");
            assert_eq!(scanned.host, args.host.is_some(), "{argv:?}");
        }
        for argv in [
            &["smelt", "--headless", "--help"][..],
            &["smelt", "-C", "/tmp", "session", "list"],
            &["smelt", "help"],
        ] {
            assert_eq!(bootstrap(argv).kind, LaunchKind::Command, "{argv:?}");
        }
    }

    #[test]
    fn bootstrap_args_detect_worktree_forms() {
        assert_eq!(
            bootstrap(&["smelt", "--worktree"]).worktree,
            Some("".into())
        );
        assert_eq!(
            bootstrap(&["smelt", "--worktree", "feature"]).worktree,
            Some("feature".into())
        );
        assert_eq!(
            bootstrap(&["smelt", "--worktree=feature"]).worktree,
            Some("feature".into())
        );
        assert_eq!(
            bootstrap(&["smelt", "-w", "feature"]).worktree,
            Some("feature".into())
        );
        assert_eq!(
            bootstrap(&["smelt", "-wfeature"]).worktree,
            Some("feature".into())
        );
    }

    #[test]
    fn bootstrap_args_detect_worktree_root_set_override() {
        assert_eq!(
            bootstrap(&[
                "smelt",
                "--set",
                "worktree_root=/tmp/worktrees",
                "--worktree"
            ])
            .worktree_root,
            Some("/tmp/worktrees".into())
        );
        assert_eq!(
            bootstrap(&[
                "smelt",
                "--set=worktree_root=.agent/worktrees",
                "--worktree"
            ])
            .worktree_root,
            Some(".agent/worktrees".into())
        );
    }

    #[test]
    fn bootstrap_args_detect_cwd_forms() {
        for args in [
            &["smelt", "-C", "repo"][..],
            &["smelt", "--cwd", "repo"],
            &["smelt", "--cwd=repo"],
            &["smelt", "-Crepo"],
            &["smelt", "-C=repo"],
            &["smelt", "diff", "branch", "-C", "repo"],
        ] {
            assert_eq!(bootstrap(args).cwd, Some("repo".into()), "{args:?}");
        }
        assert_eq!(bootstrap(&["smelt", "--", "-C", "repo"]).cwd, None);
    }

    #[test]
    fn config_flags_apply_before_parsing_in_any_position() {
        let args = bootstrap(&[
            "smelt",
            "--config",
            "work",
            "--lua",
            "-- first",
            "config",
            "check",
            "--lua=second()",
        ]);
        assert_eq!(args.config, Some("work".into()));
        assert_eq!(args.lua, ["-- first", "second()"]);
        assert!(!args.clean);
        assert_eq!(
            bootstrap(&["smelt", "--config=work"]).config,
            Some("work".into())
        );
        assert!(bootstrap(&["smelt", "upgrade", "--clean"]).clean);
        assert!(bootstrap(&["smelt", "--", "--clean"]).lua.is_empty());
        assert!(!bootstrap(&["smelt", "--", "--clean"]).clean);

        assert_eq!(
            cli_args(["--clean", "config", "--config", "x", "--lua=y", "check"]),
            ["config", "check"]
        );
    }

    #[test]
    fn lua_subcommands_parse_free_args_and_cwd() {
        let commands = [smelt_core::lua::CommandSpec {
            name: "diff".into(),
            description: Some("Review changes".into()),
            args: Some(smelt_core::lua::Operand {
                name: "VIEW".into(),
                description: None,
            }),
            ..Default::default()
        }];
        for argv in [
            &["smelt", "-C", "repo", "diff", "branch", "main"][..],
            &["smelt", "diff", "-C", "repo", "branch", "main"],
            &["smelt", "diff", "branch", "main", "--cwd=repo"],
            &["smelt", "diff", "-Crepo", "branch", "main"],
        ] {
            let (args, command) = cli(argv, &commands);
            let command = command.expect("a Lua subcommand");
            assert_eq!(command.name, "diff");
            assert_eq!(command.args, ["branch", "main"]);
            assert!(args.command.is_none() && args.message.is_none());
        }
        // After another top-level flag a bare word is the message, as with
        // built-in subcommands.
        for (argv, message) in [
            (&["smelt", "fix it"][..], "fix it"),
            (&["smelt", "--", "-C"], "-C"),
            (&["smelt", "--headless", "diff"], "diff"),
        ] {
            let (args, command) = cli(argv, &commands);
            assert_eq!((command, args.message.as_deref()), (None, Some(message)));
        }
    }

    #[test]
    fn bootstrap_args_ignore_worktree_for_help_version_and_separator() {
        for argv in [
            ["smelt", "--help", "--worktree=x"],
            ["smelt", "--worktree=x", "-v"],
            ["smelt", "--", "--worktree=x"],
        ] {
            assert_eq!(bootstrap(&argv).worktree, None, "{argv:?}");
        }
    }
}
