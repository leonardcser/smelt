//! Programs to run for a UI, wherever they run.
use crate::SessionError;
use tokio::process::Command;

/// The `ssh` options for a program that uses a terminal.
pub(crate) const TERMINAL: [&str; 3] = ["-t", "-o", "LogLevel=ERROR"];
/// Those for one that uses pipes.
pub(crate) const PIPES: [&str; 1] = ["-T"];
/// A connection that went silent ends, so it can open again. Whoever opens a
/// shared one does so for all of its users.
const KEEP_ALIVE: [&str; 2] = ["-o", "ServerAliveInterval=5"];

/// A program such as an editor or a shell.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Program {
    /// Its name and arguments.
    pub argv: Vec<String>,
    /// An absolute directory to run in, or that of whoever runs it.
    pub cwd: Option<String>,
    /// Variables to add to its environment.
    pub env: Vec<(String, String)>,
}

impl Program {
    /// The `ssh` that runs it on the machine `destination`.
    pub(crate) fn over_ssh(
        self,
        options: &[impl AsRef<str>],
        destination: &str,
    ) -> Result<Self, SessionError> {
        if self.argv.is_empty() {
            return Err("no program to run".into());
        }
        let mut line = String::new();
        if let Some(cwd) = &self.cwd {
            line = format!("cd {} && ", quote(cwd));
        }
        line.push_str("exec env");
        let env = self
            .env
            .iter()
            .map(|(name, value)| format!("{name}={value}"));
        for word in env.chain(self.argv) {
            line.push(' ');
            line.push_str(&quote(&word));
        }
        Ok(ssh(options, destination, login_shell(&line)))
    }

    /// The command that runs it on this machine.
    pub(crate) fn command(self) -> Result<Command, SessionError> {
        let (name, arguments) = self.argv.split_first().ok_or("no program to run")?;
        let mut command = Command::new(name);
        command.args(arguments).envs(self.env);
        if let Some(cwd) = self.cwd {
            command.current_dir(cwd);
        }
        Ok(command)
    }
}

/// The `ssh` that runs `line` on the machine `destination`.
pub(crate) fn ssh(options: &[impl AsRef<str>], destination: &str, line: String) -> Program {
    let options = options.iter().map(AsRef::as_ref);
    let words = ["ssh"].into_iter().chain(options).chain(KEEP_ALIVE);
    let words = words.chain(["--", destination, &line]);
    Program {
        argv: words.map(str::to_owned).collect(),
        ..Program::default()
    }
}

/// Runs `line` in the user's login shell, which knows where programs are
/// installed.
pub(crate) fn login_shell(line: &str) -> String {
    format!(r#"exec "$SHELL" -lc {}"#, quote(line))
}

/// `word` as every shell reads it literally.
fn quote(word: &str) -> String {
    format!("'{}'", word.replace('\'', r"'\''"))
}
