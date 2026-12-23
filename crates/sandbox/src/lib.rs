//! Run commands so they can write only inside chosen directories and cannot
//! see hidden paths.
//!
//! The network and other processes stay reachable. [`Policy::reach`] says what
//! the command may do with a path. The kernel enforces the policy, and every
//! child process inherits it. The [`Policy::hidden_env`] variables are removed
//! from the environment.
//!
//! Engines:
//! - Linux: bubblewrap (`bwrap`), which mounts the file system read-only,
//!   mounts the writable directories read-write, and mounts an empty,
//!   unreadable entry over each hidden path.
//! - macOS: Seatbelt, by running the program under `/usr/bin/sandbox-exec`.
//!
//! Without an engine, [`backend`] reports why, and [`command`] fails.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

#[cfg(target_os = "linux")]
mod bwrap;
#[cfg(target_os = "macos")]
mod seatbelt;

#[cfg(target_os = "linux")]
use bwrap::Bwrap as Engine;
#[cfg(target_os = "macos")]
use seatbelt::Seatbelt as Engine;

/// The engine that enforces the sandbox on this machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Bubblewrap,
    Seatbelt,
}

impl Backend {
    pub fn name(self) -> &'static str {
        match self {
            Backend::Bubblewrap => "bwrap",
            Backend::Seatbelt => "seatbelt",
        }
    }
}

/// What a sandboxed command may do with a path, strictest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Reach {
    /// Neither read nor write.
    Hidden,
    Read,
    /// Read, and create, change and delete entries.
    Write,
}

/// What a sandboxed command may touch.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Policy {
    /// What the command may do beneath each path. The deepest entry that
    /// holds a path decides. Paths that do not exist are ignored.
    pub paths: BTreeMap<PathBuf, Reach>,
    /// Whether paths that no entry holds can be written. They can always be
    /// read.
    pub write_elsewhere: bool,
    /// Environment variables the command does not get, such as API keys.
    pub hidden_env: Vec<String>,
}

impl Policy {
    /// What the command may do with `path`.
    pub fn reach(&self, path: &Path) -> Reach {
        self.reach_beneath(path.ancestors())
    }

    /// What the deepest entry among `holders`, deepest first, allows.
    fn reach_beneath<'a>(&self, mut holders: impl Iterator<Item = &'a Path>) -> Reach {
        holders
            .find_map(|holder| self.paths.get(holder))
            .copied()
            .unwrap_or(if self.write_elsewhere {
                Reach::Write
            } else {
                Reach::Read
            })
    }

    /// Lets the command do at most `reach` beneath `path`.
    pub fn restrict(&mut self, path: PathBuf, reach: Reach) {
        self.paths
            .entry(path)
            .and_modify(|current| *current = reach.min(*current))
            .or_insert(reach);
    }

    /// The entries that change what their path inherits, each after the ones
    /// that hold it.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn changes(&self) -> impl Iterator<Item = (&Path, Reach)> {
        // Paths sort by component, so a directory comes before its content.
        self.paths
            .iter()
            .map(|(path, reach)| (path.as_path(), *reach))
            .filter(|(path, reach)| self.reach_beneath(path.ancestors().skip(1)) != *reach)
    }
}

/// The engine on this machine, or why there is none. The probe runs once
/// per process.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn backend() -> Result<Backend, String> {
    #[cfg(target_os = "linux")]
    const BACKEND: Backend = Backend::Bubblewrap;
    #[cfg(target_os = "macos")]
    const BACKEND: Backend = Backend::Seatbelt;
    engine().map(|_| BACKEND)
}

/// The engine on this machine, or why there is none.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn backend() -> Result<Backend, String> {
    Err("no sandbox for this platform".into())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn engine() -> Result<&'static Engine, String> {
    static ENGINE: std::sync::OnceLock<Result<Engine, String>> = std::sync::OnceLock::new();
    ENGINE
        .get_or_init(Engine::probe)
        .as_ref()
        .map_err(Clone::clone)
}

/// A command that runs `program` inside the sandbox described by `policy`.
/// Add arguments, environment and stdio to it as usual. Fails when no engine
/// is available, so a caller can never run unsandboxed by accident.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn command(program: impl AsRef<OsStr>, policy: &Policy) -> io::Result<Command> {
    let engine = engine().map_err(io::Error::other)?;
    let mut canonical = Policy {
        write_elsewhere: policy.write_elsewhere,
        ..Policy::default()
    };
    for (path, reach) in &policy.paths {
        if let Ok(path) = path.canonicalize() {
            canonical.restrict(path, *reach);
        }
    }
    let mut command = engine.command(program.as_ref(), &canonical);
    for name in &policy.hidden_env {
        command.env_remove(name);
    }
    Ok(command)
}

/// A command that runs `program` inside the sandbox described by `policy`.
/// Always fails: this platform has no engine.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn command(_program: impl AsRef<OsStr>, _policy: &Policy) -> io::Result<Command> {
    Err(io::Error::other(backend().unwrap_err()))
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests;
