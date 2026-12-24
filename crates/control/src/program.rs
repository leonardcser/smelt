//! Programs on the terminal of a UI, wherever they run.
use crate::SessionError;

/// A program that uses a terminal, such as an editor or a shell.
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
    pub(crate) fn over_ssh(self, destination: &str) -> Result<Self, SessionError> {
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
        let ssh = ["ssh", "-t", "-o", "LogLevel=ERROR", "--", destination];
        let mut argv: Vec<_> = ssh.map(str::to_owned).into();
        argv.push(login_shell(&line));
        Ok(Self {
            argv,
            ..Self::default()
        })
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
