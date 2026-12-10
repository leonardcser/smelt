use crate::Args;
use protocol::{AgentMode, ReasoningEffort};

/// What startup learns from argv before Lua or clap runs.
pub struct Launch {
    pub cwd: std::path::PathBuf,
    /// The `--prompt-file` contents. Read errors surface after the full CLI parse.
    pub initial_message: Result<Option<String>, String>,
    /// The frontend that will host the Lua runtime, fixed before any config loads.
    pub frontend: smelt_core::FrontendKind,
    /// The user config `--config` or `--clean` selects.
    pub config: smelt_paths::UserConfig,
    /// The `--lua` snippets, in order.
    pub lua: Vec<String>,
}

pub fn prepare_launch<I, S>(args: I, mut cwd: std::path::PathBuf) -> Launch
where
    I: IntoIterator<Item = S>,
    S: Into<std::ffi::OsString>,
{
    let bootstrap = scan_bootstrap_args(args);
    // A relative `--config` names a path from where smelt was started.
    let config = user_config(bootstrap.config.as_deref(), bootstrap.clean);
    if let Some(ref dir) = bootstrap.cwd {
        enter_startup_cwd(&mut cwd, dir);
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
        frontend: if bootstrap.headless {
            smelt_core::FrontendKind::Headless
        } else {
            smelt_core::FrontendKind::Tui
        },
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
/// [`prepare_launch`] already applied. Clap rejects top-level flags next to
/// a subcommand, so dropping them lets them come before or after one.
pub fn clap_args<I, S>(args: I) -> Vec<std::ffi::OsString>
where
    I: IntoIterator<Item = S>,
    S: Into<std::ffi::OsString>,
{
    let mut out = Vec::new();
    let mut iter = args.into_iter().map(Into::into);
    while let Some(arg) = iter.next() {
        if arg == "--" {
            out.push(arg);
            out.extend(iter);
            break;
        }
        match launch_flag(&arg) {
            None => out.push(arg),
            Some(LaunchArg::Bare(_) | LaunchArg::Attached(..)) => {}
            // Without a value, let clap report it missing.
            Some(LaunchArg::Separate(_)) => {
                if iter.next().is_none() {
                    out.push(arg);
                }
            }
        }
    }
    out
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
    /// Runs without a terminal UI: `--headless` or `--acp`.
    headless: bool,
    config: Option<std::path::PathBuf>,
    clean: bool,
    lua: Vec<String>,
}

fn scan_bootstrap_args<I, S>(args: I) -> BootstrapArgs
where
    I: IntoIterator<Item = S>,
    S: Into<std::ffi::OsString>,
{
    let mut cwd = None;
    let mut worktree = None;
    let mut worktree_root = None;
    let mut prompt_file = None;
    let mut headless = false;
    let mut config = None;
    let mut clean = false;
    let mut lua = Vec::new();
    let mut after_separator = false;
    let mut iter = args.into_iter().map(Into::into).skip(1).peekable();
    while let Some(arg) = iter.next() {
        let s = arg.to_string_lossy();
        if matches!(s.as_ref(), "--help" | "-h" | "--version" | "-v") {
            return BootstrapArgs::default();
        }
        if s == "--" {
            after_separator = true;
            continue;
        }
        if after_separator {
            continue;
        }
        if s == "--headless" || s == "--acp" {
            headless = true;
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
        headless,
        config,
        clean,
        lua,
    }
}

/// Immutable command-line and remembered selections captured before normal Lua
/// configuration is evaluated.
#[derive(Clone)]
pub struct StartupInputs {
    pub startup_overrides: smelt_core::StartupOverrides,
    pub selections: smelt_core::RuntimeSelections,
}

/// Fully resolved startup parameters produced before the engine starts.
pub struct ResolvedStartup {
    pub runtime: smelt_core::RuntimeState,
    pub startup_overrides: smelt_core::StartupOverrides,
    pub startup_selections: smelt_core::RuntimeSelections,
    pub managed_models: smelt_core::ManagedModels,
    pub startup_auth_error: Option<String>,
}

/// Parse immutable startup policy without depending on declarations from normal
/// Lua configuration. Interactive startup resolves these inputs again after the
/// generation-zero load has declared its final model and mode catalogs.
pub fn parse(args: &Args, env: &engine::env::RuntimeEnv) -> StartupInputs {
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
        provider_type: args.r#type.clone(),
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
        mode: recent.mode(),
        reasoning_effort: recent.reasoning_effort,
    };

    StartupInputs {
        startup_overrides,
        selections,
    }
}

fn resolve_inputs(
    inputs: StartupInputs,
    mut cfg: smelt_core::config::Config,
    registered_modes: &[AgentMode],
    headless: bool,
    validate_auth: bool,
) -> ResolvedStartup {
    let mut managed_models = smelt_core::ManagedModels::load(&cfg, 0);
    managed_models.inject_providers(&mut cfg);
    managed_models.sync_desired(&cfg, 0);
    let mut available_models = cfg.resolve_models();
    managed_models.inject(&cfg, &mut available_models);

    let mut runtime = smelt_core::resolve_runtime(smelt_core::RuntimeInputs {
        config: &cfg,
        startup: &inputs.startup_overrides,
        available_models: &available_models,
        registered_modes,
        selections: &inputs.selections,
        previous: None,
        headless,
    })
    .unwrap_or_else(|error| {
        eprintln!("error: {error}");
        std::process::exit(1);
    });

    let startup_auth_error = validate_auth
        .then(|| smelt_core::credentials::mark_missing_credentials(&mut runtime, &managed_models))
        .flatten();

    ResolvedStartup {
        runtime,
        startup_overrides: inputs.startup_overrides,
        startup_selections: inputs.selections,
        managed_models,
        startup_auth_error,
    }
}

/// Resolve fully evaluated configuration for headless startup.
pub fn resolve(
    args: &Args,
    cfg: smelt_core::config::Config,
    registered_modes: &[AgentMode],
    env: &engine::env::RuntimeEnv,
) -> ResolvedStartup {
    resolve_inputs(
        parse(args, env),
        cfg,
        registered_modes,
        args.without_ui(),
        true,
    )
}

/// Resolve a safe interactive shell before normal Lua configuration runs. Model
/// and mode selections are intentionally deferred until the live frontend has
/// completed the generation-zero load.
pub fn resolve_provisional(
    inputs: &StartupInputs,
    cfg: smelt_core::config::Config,
    registered_modes: &[AgentMode],
) -> ResolvedStartup {
    let mut provisional = inputs.clone();
    provisional.startup_overrides.model = None;
    provisional.startup_overrides.mode = None;
    provisional.startup_overrides.mode_cycle = None;
    provisional.startup_overrides.reasoning_effort = None;
    provisional.startup_overrides.reasoning_cycle = None;
    provisional.selections = smelt_core::RuntimeSelections::default();
    let mut resolved = resolve_inputs(provisional, cfg, registered_modes, false, false);
    resolved.startup_overrides = inputs.startup_overrides.clone();
    resolved.startup_selections = inputs.selections.clone();
    resolved
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn bootstrap(args: &[&str]) -> BootstrapArgs {
        scan_bootstrap_args(args.iter().copied())
    }

    #[test]
    fn provisional_startup_defers_reasoning_until_custom_models_are_loaded() {
        let inputs = StartupInputs {
            startup_overrides: smelt_core::StartupOverrides {
                model: Some("box/custom-model".into()),
                reasoning_effort: Some(ReasoningEffort::Low),
                reasoning_cycle: Some(vec![ReasoningEffort::Off, ReasoningEffort::Low]),
                ..Default::default()
            },
            selections: smelt_core::RuntimeSelections::default(),
        };
        let mut config = smelt_core::config::Config::default();
        config.defaults.model = Some("placeholder/model".into());
        config.providers.push(smelt_core::config::ProviderConfig {
            name: Some("placeholder".into()),
            provider_type: Some("openai-compatible".into()),
            api_base: Some("https://example.invalid/v1".into()),
            api_key_env: None,
            models: vec![protocol::ModelConfig {
                name: Some("model".into()),
                supports_reasoning: Some(false),
                ..Default::default()
            }],
            agent: None,
        });

        let resolved = resolve_provisional(&inputs, config, &[]);
        assert_eq!(resolved.runtime.reasoning_effort, ReasoningEffort::Off);
        assert_eq!(
            resolved.startup_overrides.model,
            inputs.startup_overrides.model
        );
        assert_eq!(
            resolved.startup_overrides.reasoning_effort,
            Some(ReasoningEffort::Low)
        );
        assert_eq!(
            resolved.startup_overrides.reasoning_cycle,
            inputs.startup_overrides.reasoning_cycle
        );
    }

    #[test]
    fn fast_flag_enables_startup_fast_mode() {
        let args = Args::try_parse_from(["smelt", "--fast", "--set", "fast_mode=false"]).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let env = engine::env::RuntimeEnv::scripted(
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

        let resolved = resolve(&args, smelt_core::config::Config::default(), &[], &env);

        assert!(resolved.runtime.settings.fast_mode);
        assert_eq!(
            resolved.startup_overrides.settings.get("fast_mode"),
            Some(&smelt_core::config::SettingValue::Bool(true))
        );
    }

    #[test]
    fn bootstrap_args_detect_headless_like_clap() {
        for argv in [
            &["smelt", "--headless", "hi"][..],
            &["smelt", "hi", "--headless"],
            &["smelt", "-C", "/tmp", "--headless", "hi"],
            &["smelt", "--headless", "--", "--headless"],
            &["smelt", "--", "--headless"],
            &["smelt", "hi"],
            &["smelt", "--acp"],
        ] {
            let args = Args::try_parse_from(clap_args(argv.iter().copied())).unwrap();
            assert_eq!(bootstrap(argv).headless, args.without_ui(), "{argv:?}");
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
    fn config_flags_apply_before_clap_in_any_position() {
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
            clap_args(["smelt", "--clean", "config", "--config", "x", "--lua=y", "check"]),
            ["smelt", "config", "check"]
        );
    }

    #[test]
    fn lua_subcommands_parse_free_args_and_cwd() {
        let commands = [tui::CommandSpec {
            name: "diff".into(),
            description: Some("Review changes".into()),
            args: Some(tui::Operand {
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
            let matches = crate::lua_cli(&[], &commands)
                .try_get_matches_from(clap_args(argv.iter().copied()))
                .unwrap();
            let (args, _, command) = crate::from_lua_matches(matches, &[], &commands);
            let command = command.expect("a Lua subcommand");
            assert_eq!(command.name, "diff");
            assert_eq!(command.args, ["branch", "main"]);
            assert!(args.command.is_none() && args.message.is_none());
        }
        for (argv, message) in [
            (&["smelt", "fix it"][..], "fix it"),
            (&["smelt", "--", "-C"], "-C"),
        ] {
            let matches = crate::lua_cli(&[], &commands)
                .try_get_matches_from(clap_args(argv.iter().copied()))
                .unwrap();
            let (args, _, command) = crate::from_lua_matches(matches, &[], &commands);
            assert_eq!((command, args.message.as_deref()), (None, Some(message)));
        }
        // After another top-level flag a bare word is the message, as with
        // built-in subcommands.
        let matches = crate::lua_cli(&[], &commands)
            .try_get_matches_from(["smelt", "--headless", "diff"])
            .unwrap();
        let (args, _, command) = crate::from_lua_matches(matches, &[], &commands);
        assert_eq!((command, args.message.as_deref()), (None, Some("diff")));
    }

    #[test]
    fn bootstrap_args_ignore_worktree_for_help_version_and_separator() {
        assert_eq!(
            bootstrap(&["smelt", "--help", "--worktree=x"]),
            BootstrapArgs::default()
        );
        assert_eq!(
            bootstrap(&["smelt", "--worktree=x", "-v"]),
            BootstrapArgs::default()
        );
        assert_eq!(
            bootstrap(&["smelt", "--", "--worktree=x"]),
            BootstrapArgs::default()
        );
    }
}
