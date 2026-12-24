//! Continue a session in a new process after `smelt.restart()`.
//!
//! The new process runs the executable at the path this one started from, so
//! it picks up an upgrade installed there meanwhile. On Unix it replaces this
//! process in place, so it keeps the process id, the terminal and the window. Elsewhere this process waits for it and exits with its status.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

pub struct Restart {
    /// Only this part is safe to print on failure.
    resume: Vec<String>,
    flags: Vec<OsString>,
    handoff: Option<PathBuf>,
    #[cfg(unix)]
    window: Option<tui::app::windows::KeptWindow>,
}

impl Restart {
    pub fn new(
        resume: Vec<String>,
        handoff: Option<PathBuf>,
        config: Vec<String>,
        explicit: Vec<(String, Option<OsString>)>,
        runtime: &smelt_core::RuntimeState,
        system_prompt_path: Option<PathBuf>,
        #[cfg(unix)] window: Option<tui::app::windows::KeptWindow>,
    ) -> Self {
        let mut flags: Vec<OsString> = config.into_iter().map(Into::into).collect();
        for (name, value) in explicit {
            // Selection flags override session metadata. Only replace them if
            // explicitly supplied, and use the user's latest selection.
            let value = match name.as_str() {
                crate::cli::RESUME_FLAG
                | "session-id"
                | "started-by"
                | "prompt-file"
                | "worktree"
                | "ephemeral"
                | "detached" => continue,
                "mode" => Some(runtime.mode.as_str().into()),
                "reasoning-effort" => Some(runtime.reasoning_effort.label().into()),
                "model" => {
                    let selection = &runtime.model_selection;
                    // A direct model's internal key is not a CLI model name.
                    let model = match selection.requested_by {
                        smelt_core::ModelSelectionSource::Direct => {
                            selection.active.as_ref().map(|m| &m.model_name)
                        }
                        _ => selection.requested_key.as_ref(),
                    };
                    model.map(OsString::from).or(value)
                }
                "system-prompt" => system_prompt_path.as_ref().map(OsString::from).or(value),
                _ => value,
            };
            // Attached values cannot be mistaken for flags, even by the bootstrap scan.
            let mut arg = OsString::from(format!("--{name}"));
            if let Some(value) = value {
                arg.push("=");
                arg.push(value);
            }
            flags.push(arg);
        }
        #[cfg(unix)]
        if window.is_none() {
            flags.push("--detached".into());
        }
        Self {
            resume,
            flags,
            handoff,
            #[cfg(unix)]
            window,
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
        #[cfg(unix)]
        {
            if let Some(window) = &self.window {
                smelt_control::window::Window::pass(&mut command, &window.link, window.pid);
                if let Some(token) = &window.resume_token {
                    command.env(tui::program_resume::TOKEN_ENV, token);
                }
            }
        }
        if let Some(path) = &self.handoff {
            command.env(tui::app::handoff::PATH_ENV, path);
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
        let (link, _window) = std::os::unix::net::UnixStream::pair().unwrap();
        let restart = Restart {
            resume: vec!["smelt".into(), "--resume".into(), "abc".into()],
            flags: vec!["--lua".into(), "private()".into()],
            handoff: Some("/run/smelt-handoff-1.json".into()),
            window: Some(tui::app::windows::KeptWindow {
                link,
                pid: 42,
                resume_token: Some("token-0123456789abcdefghij".into()),
            }),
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
        assert_eq!(
            env(tui::app::handoff::PATH_ENV),
            Some("/run/smelt-handoff-1.json")
        );
        assert_eq!(restart.hint().as_deref(), Some("smelt --resume abc"));
    }
}
