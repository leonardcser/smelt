//! Continue a session in a new process after `smelt.restart()`.
//!
//! The new process runs the executable at the path this one started from, so
//! it picks up an upgrade installed there meanwhile. On Unix it replaces this
//! process in place: the terminal, the process id and the job control stay the
//! same. Elsewhere this process waits for it and exits with its status.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Command;

pub struct Restart {
    exe: PathBuf,
    argv: Vec<String>,
    /// Program Resume token this process read at startup and hid from its
    /// environment. The new process reports the session again with it.
    program_resume_token: Option<OsString>,
}

impl Restart {
    /// `argv[0]` names the program; `exe` is what runs. `config` is the
    /// `--config` path this process loaded.
    pub fn new(
        exe: PathBuf,
        mut argv: Vec<String>,
        config: Option<PathBuf>,
        program_resume_token: Option<OsString>,
    ) -> Self {
        if let Some(config) = config {
            argv.push("--config".into());
            argv.push(config.to_string_lossy().into_owned());
        }
        Self {
            exe,
            argv,
            program_resume_token,
        }
    }

    fn command(&self) -> Command {
        let mut command = Command::new(&self.exe);
        if let Some(args) = self.argv.get(1..) {
            command.args(args);
        }
        #[cfg(unix)]
        if let Some(program) = self.argv.first() {
            use std::os::unix::process::CommandExt;
            command.arg0(program);
        }
        if let Some(token) = &self.program_resume_token {
            command.env(tui::program_resume::TOKEN_ENV, token);
        }
        command
    }

    /// Run the new process. Returns only if it could not start.
    pub fn run(self) -> std::io::Error {
        use std::io::Write;
        let _ = std::io::stdout().flush();
        let _ = std::io::stderr().flush();
        // The session's first launch printed a blank line under the shell
        // command, and the new process prints one too. Step back onto it.
        print!("\x1b[1F");
        let _ = std::io::stdout().flush();
        let mut command = self.command();
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.exec()
        }
        #[cfg(not(unix))]
        match command.status() {
            Ok(status) => std::process::exit(status.code().unwrap_or(1)),
            Err(error) => error,
        }
    }

    /// The command a user can run instead when the restart fails.
    pub fn hint(&self) -> Option<String> {
        smelt_core::process::shell_join(&self.argv)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn command_runs_the_executable_under_the_resume_program_name() {
        let restart = Restart::new(
            PathBuf::from("/opt/smelt/bin/smelt"),
            vec!["smelt".into(), "--resume".into(), "abc".into()],
            Some(PathBuf::from("/home/u/init.lua")),
            Some("token-0123456789abcdefghij".into()),
        );
        let command = restart.command();
        assert_eq!(command.get_program(), "/opt/smelt/bin/smelt");
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            ["--resume", "abc", "--config", "/home/u/init.lua"]
        );
        assert_eq!(
            command.get_envs().collect::<Vec<_>>(),
            [(
                std::ffi::OsStr::new(tui::program_resume::TOKEN_ENV),
                Some(std::ffi::OsStr::new("token-0123456789abcdefghij"))
            )]
        );
        assert_eq!(
            restart.hint().as_deref(),
            Some("smelt --resume abc --config /home/u/init.lua")
        );
    }
}
