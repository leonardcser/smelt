//! Continue a session or its UI in a new process after `smelt.restart()`.
//!
//! The new process runs the executable at the path this one started from, so
//! it picks up an upgrade installed there meanwhile. On Unix it replaces this
//! process in place, so it keeps the process id and the terminal. Elsewhere
//! this process waits for it and exits with its status.

use smelt_harness::lifecycle::exit::HANDOFF_ENV;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

pub struct Restart {
    /// Only this part is safe to print on failure.
    resume: Vec<String>,
    flags: Vec<OsString>,
    handoff: Option<PathBuf>,
    resume_token: Option<String>,
}

/// Flags that choose what this process does, not how its session works. The
/// config flags are kept apart.
const PROCESS_FLAGS: [&str; 12] = [
    crate::cli::RESUME_FLAG,
    "session-id",
    "started-by",
    "prompt-file",
    "worktree",
    "ephemeral",
    "detached",
    "attended",
    "host",
    "preview",
    "acp",
    "bench",
];

/// Session flags that override what a saved session remembers.
const CHOICES: [&str; 3] = ["model", "mode", "reasoning-effort"];

/// The launch flags in `explicit` for the sessions that a window starts.
pub fn window_flags(
    explicit: &[(String, Option<OsString>)],
    ephemeral: bool,
) -> tui::app::SessionFlags {
    let (new, all) =
        session_flags(explicit).partition::<Vec<_>, _>(|(name, _)| CHOICES.contains(name));
    let args = |flags: Vec<(&str, Option<&OsString>)>| {
        let args = flags.into_iter().map(|(name, value)| flag(name, value));
        args.collect::<Vec<_>>()
    };
    let mut new = args(new);
    new.extend(ephemeral.then(|| flag("ephemeral", None)));
    tui::app::SessionFlags {
        all: args(all),
        new,
    }
}

/// The launch flags in `explicit` that say how the session works.
pub fn session_flags(
    explicit: &[(String, Option<OsString>)],
) -> impl Iterator<Item = (&str, Option<&OsString>)> {
    let flags = explicit.iter();
    flags
        .map(|(name, value)| (name.as_str(), value.as_ref()))
        .filter(|(name, _)| !PROCESS_FLAGS.contains(name))
}

/// What the user chose last for the flag `name` of `CHOICES`.
fn chosen(name: &str, runtime: &smelt_core::RuntimeState) -> Option<OsString> {
    match name {
        "mode" => Some(runtime.mode.as_str().into()),
        "reasoning-effort" => Some(runtime.reasoning_effort.label().into()),
        _ => {
            let selection = &runtime.model_selection;
            // A direct model's internal key is not a CLI model name.
            let model = match selection.requested_by {
                smelt_core::ModelSelectionSource::Direct => {
                    selection.active.as_ref().map(|m| &m.model_name)
                }
                _ => selection.requested_key.as_ref(),
            };
            model.map(OsString::from)
        }
    }
}

/// Attached values cannot be mistaken for flags, even by the bootstrap scan.
pub fn flag(name: &str, value: Option<&OsString>) -> OsString {
    let mut arg = OsString::from(format!("--{name}"));
    if let Some(value) = value {
        arg.push("=");
        arg.push(value);
    }
    arg
}

impl Restart {
    pub fn new(
        resume: Vec<String>,
        handoff: Option<PathBuf>,
        config: Vec<String>,
        explicit: &[(String, Option<OsString>)],
        selections: Option<&smelt_core::RuntimeState>,
        system_prompt_path: Option<PathBuf>,
        resume_token: Option<String>,
    ) -> Self {
        let mut flags: Vec<OsString> = config.into_iter().map(Into::into).collect();
        for (name, value) in session_flags(explicit) {
            // These override what the saved session remembers, so they need
            // the user's latest choice.
            let value = match name {
                _ if CHOICES.contains(&name) => match selections {
                    Some(selections) => chosen(name, selections).or(value.cloned()),
                    None => continue,
                },
                "system-prompt" => system_prompt_path
                    .as_ref()
                    .map(OsString::from)
                    .or(value.cloned()),
                _ => value.cloned(),
            };
            flags.push(flag(name, value.as_ref()));
        }
        Self {
            resume,
            flags,
            handoff,
            resume_token,
        }
    }

    fn command(&self, exe: &Path) -> Command {
        let mut command = Command::new(exe);
        command.args(self.resume.iter().skip(1)).args(&self.flags);
        #[cfg(unix)]
        if let Some(program) = self.resume.first() {
            use std::os::unix::process::CommandExt;
            command.arg0(program);
        }
        if let Some(token) = &self.resume_token {
            command.env(tui::program_resume::TOKEN_ENV, token);
        }
        if let Some(path) = &self.handoff {
            command.env(HANDOFF_ENV, path);
        }
        command
    }

    /// Run the new process. Returns only if it could not start.
    pub fn run(&self, exe: &Path) -> std::io::Error {
        use std::io::Write;
        let _ = std::io::stdout().flush();
        let _ = std::io::stderr().flush();
        let mut command = self.command(exe);
        #[cfg(unix)]
        let error = {
            use std::os::unix::process::CommandExt;
            command.exec()
        };
        #[cfg(not(unix))]
        let error = match command.status() {
            Ok(status) => std::process::exit(status.code().unwrap_or(1)),
            Err(error) => error,
        };
        if let Some(path) = &self.handoff {
            let _ = std::fs::remove_file(path);
        }
        error
    }

    /// The command a user can run instead when the restart fails.
    pub fn hint(&self) -> Option<String> {
        smelt_tools::process::shell_join(&self.resume)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn command_runs_the_executable_under_the_resume_program_name() {
        let restart = Restart {
            resume: vec!["smelt".into(), "--resume".into(), "abc".into()],
            flags: vec!["--lua".into(), "private()".into()],
            handoff: Some("/run/smelt-handoff-1.json".into()),
            resume_token: Some("token-0123456789abcdefghij".into()),
        };
        let command = restart.command(Path::new("/opt/smelt/bin/smelt"));
        assert_eq!(command.get_program(), "/opt/smelt/bin/smelt");
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            ["--resume", "abc", "--lua", "private()"]
        );
        let env = |name: &str| {
            let mut vars = command.get_envs();
            vars.find_map(|(key, value)| (key == name).then_some(value?.to_str()?))
        };
        assert_eq!(
            env(tui::program_resume::TOKEN_ENV),
            Some("token-0123456789abcdefghij")
        );
        assert_eq!(env(HANDOFF_ENV), Some("/run/smelt-handoff-1.json"));
        assert_eq!(restart.hint().as_deref(), Some("smelt --resume abc"));
    }
}
