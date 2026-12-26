//! How a process ends, and what it leaves for the one that goes on from it.

use serde::{de::DeserializeOwned, Serialize};
pub use smelt_core::host::ExitStatus;
use std::io;
use std::path::{Path, PathBuf};

/// What ends a session or its UI.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ExitKind {
    /// The user, or Lua through `smelt.quit()`, quit.
    #[default]
    Quit,
    /// `smelt.restart()` goes on in a new process.
    Restart,
    /// The UI leaves, and the session goes on in the background.
    Detach,
    /// The terminal closed.
    Closed,
    /// A signal ended the process.
    Terminated,
}

impl ExitKind {
    /// `reason` of the exit-time `unload` event.
    pub fn reason(self) -> &'static str {
        match self {
            Self::Quit => "quit",
            Self::Restart => "restart",
            Self::Detach => "detach",
            Self::Closed | Self::Terminated => "terminated",
        }
    }
}

/// The program that a command shown to the user, or a new process, runs:
/// `smelt` when that name on `PATH` runs this binary, else the binary's path.
/// Resolved at startup, as an in-place upgrade later renames the running
/// binary.
pub struct Program(String);

impl Program {
    pub fn resolve() -> Self {
        Self(running_program())
    }

    /// The command that runs the session `id`, which may not be saved yet,
    /// without a UI.
    pub fn run(&self, id: &str, background: bool) -> Vec<String> {
        let stay = match background {
            true => "--detached",
            false => "--attended",
        };
        vec![self.0.clone(), stay.into(), format!("--session-id={id}")]
    }

    /// The command that shows the session at `address`.
    pub fn resume(&self, address: String) -> Vec<String> {
        vec![self.0.clone(), "--resume".into(), address]
    }
}

fn running_program() -> String {
    let Ok(exe) = std::env::current_exe() else {
        return "smelt".to_string();
    };
    let canonical = |path: &std::path::Path| std::fs::canonicalize(path).ok();
    let exe_canonical = canonical(&exe);
    let name = format!("smelt{}", std::env::consts::EXE_SUFFIX);
    let on_path = std::env::var_os("PATH").is_some_and(|paths| {
        std::env::split_paths(&paths)
            .map(|dir| dir.join(&name))
            .find(|candidate| candidate.is_file())
            .is_some_and(|found| exe_canonical.is_some() && canonical(&found) == exe_canonical)
    });
    if on_path {
        "smelt".to_string()
    } else {
        exe.to_string_lossy().into_owned()
    }
}

/// What a restart continues in.
pub struct NextProcess<'a, H> {
    /// The command that shows or runs the session.
    pub argv: Vec<String>,
    /// What the user chose since the launch, for a process that runs the
    /// session. One that shows it hears that from the session.
    pub selections: Option<&'a smelt_core::RuntimeState>,
    pub handoff: &'a H,
    /// The launch flags of this process are about its session, so another one
    /// does not get them.
    pub same_session: bool,
}

/// Names the handoff file for the process that goes on.
///
/// The two processes may run different smelt versions, so a new field of a
/// handoff needs a default.
pub const HANDOFF_ENV: &str = "SMELT_HANDOFF";

/// Writes `handoff` to a new file in `dir` that only this user can read.
pub fn save_handoff(handoff: &impl Serialize, dir: &Path) -> io::Result<PathBuf> {
    let mut file = tempfile::Builder::new()
        .prefix("smelt-handoff-")
        .suffix(".json")
        .tempfile_in(dir)?;
    serde_json::to_writer(file.as_file_mut(), handoff)?;
    let (_, path) = file.keep()?;
    Ok(path)
}

/// Reads the handoff file at `path` and removes it.
pub fn take_handoff<H: DeserializeOwned>(path: &Path) -> io::Result<H> {
    let read = std::fs::read(path);
    let _ = std::fs::remove_file(path);
    Ok(serde_json::from_slice(&read?)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_handoff_file_is_private_and_read_once() {
        let dir = tempfile::tempdir().unwrap();
        let handoff = vec!["é".to_owned()];
        let path = save_handoff(&handoff, dir.path()).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert_eq!(take_handoff::<Vec<String>>(&path).unwrap(), handoff);
        assert!(!path.exists());
    }
}
