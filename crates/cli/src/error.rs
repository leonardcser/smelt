use std::fmt;

/// Why [`crate::Command::parse`] returned no matches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    /// `-h`, `--help` or `help` asked for help.
    Help,
    /// `-v` or `--version` asked for the version.
    Version,
    /// The command line is invalid.
    Invalid,
}

/// Help or the version to print, or what is wrong with a command line.
#[derive(Clone, Debug)]
pub struct Error {
    kind: ErrorKind,
    message: String,
    text: String,
}

impl Error {
    pub(crate) fn help(text: String) -> Self {
        Self {
            kind: ErrorKind::Help,
            message: text.clone(),
            text,
        }
    }

    pub(crate) fn version(text: String) -> Self {
        Self {
            kind: ErrorKind::Version,
            message: text.clone(),
            text,
        }
    }

    /// An invalid command line, reported with a `tip` and the `usage` lines
    /// of the command it reached.
    pub(crate) fn invalid(message: String, tip: Option<String>, usage: &str, help: bool) -> Self {
        let mut text = format!("error: {message}\n");
        if let Some(tip) = tip {
            text.push_str(&format!("\n  tip: {tip}\n"));
        }
        text.push('\n');
        text.push_str(usage);
        if help {
            text.push_str("\nFor more information, try '--help'.\n");
        }
        Self {
            kind: ErrorKind::Invalid,
            message,
            text,
        }
    }

    /// An invalid command line reported with the whole help of its command.
    pub(crate) fn invalid_with_help(message: String, help: String) -> Self {
        Self {
            kind: ErrorKind::Invalid,
            message,
            text: help,
        }
    }

    pub fn kind(&self) -> ErrorKind {
        self.kind
    }

    /// What is wrong, without usage or tips, or the text to print for help
    /// and the version.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// Print help and the version on stdout and exit with status 0, or the
    /// error on stderr and exit with status 2.
    pub fn exit(&self) -> ! {
        if self.kind == ErrorKind::Invalid {
            eprint!("{}", self.text);
            std::process::exit(2);
        }
        print!("{}", self.text);
        let _ = std::io::Write::flush(&mut std::io::stdout());
        std::process::exit(0);
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

impl std::error::Error for Error {}
