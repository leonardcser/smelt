//! Commands that take over the terminal, such as an editor.

use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::process::{ChildStderr, Command, Stdio};

/// Most error output a command keeps: the end of it, where it says why it
/// failed.
const KEPT_ERROR_BYTES: usize = 64 * 1024;

/// A command that takes over the terminal until it exits.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalCommand {
    pub argv: Vec<String>,
    pub cwd: PathBuf,
    /// Also return the end of what it prints to stderr.
    pub keep_errors: bool,
}

/// How a [`TerminalCommand`] ended.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finished {
    pub success: bool,
    /// Its exit status in words.
    pub status: String,
    pub errors: String,
}

impl TerminalCommand {
    /// Run it on the standard streams of this process, which must belong to
    /// the terminal.
    pub fn run(&self) -> io::Result<Finished> {
        let (program, args) = self
            .argv
            .split_first()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "empty command"))?;
        let mut command = Command::new(program);
        command
            .args(args)
            .current_dir(&self.cwd)
            .env("PWD", &self.cwd);
        if self.keep_errors {
            command.stderr(Stdio::piped());
        }
        let mut child = command.spawn()?;
        let errors = child.stderr.take().map(tee_to_terminal);
        let status = child.wait()?;
        let errors = errors
            .and_then(|reader| reader.join().ok())
            .unwrap_or_default();
        Ok(Finished {
            success: status.success(),
            status: status.to_string(),
            errors: String::from_utf8_lossy(&errors).trim().to_owned(),
        })
    }
}

/// Copy `pipe` to the terminal as it arrives, and return the end of it once
/// every writer closed it.
fn tee_to_terminal(mut pipe: ChildStderr) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut kept = Vec::new();
        let mut chunk = [0u8; 4096];
        let mut terminal = io::stdout();
        while let Ok(read) = pipe.read(&mut chunk) {
            if read == 0 {
                break;
            }
            let _ = terminal.write_all(&chunk[..read]);
            let _ = terminal.flush();
            kept.extend_from_slice(&chunk[..read]);
            let excess = kept.len().saturating_sub(KEPT_ERROR_BYTES);
            kept.drain(..excess);
        }
        kept
    })
}
