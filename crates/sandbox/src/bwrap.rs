//! bubblewrap: the Linux sandbox. `bwrap` runs the program in a new mount
//! namespace: `/` read-only (or read-write when writes are unrestricted),
//! then every path the policy treats differently from the directory that holds
//! it. A hidden directory is an unreadable empty one, and a hidden file is
//! `/dev/null`, which cannot be opened because `bwrap` mounts it without
//! devices.

use std::ffi::OsStr;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use crate::{Policy, Reach};

/// The `bwrap` binary that passed the probe.
#[derive(Debug)]
pub(crate) struct Bwrap {
    path: PathBuf,
}

impl Bwrap {
    /// Find `bwrap` on `PATH` and run it once. It fails where user
    /// namespaces are blocked, so only a real run proves it works.
    pub(crate) fn probe() -> Result<Self, String> {
        let path = std::env::var_os("PATH")
            .iter()
            .flat_map(std::env::split_paths)
            .map(|dir| dir.join("bwrap"))
            .find(|path| path.is_file())
            .ok_or("bubblewrap (`bwrap`) is not installed")?;
        let output = Command::new(&path)
            .args(["--ro-bind", "/", "/", "--dev-bind", "/dev", "/dev", "true"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .output()
            .map_err(|error| format!("cannot run {}: {error}", path.display()))?;
        if output.status.success() {
            return Ok(Self { path });
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(format!(
            "bubblewrap cannot create a sandbox here, often because user namespaces are blocked: {}",
            stderr.trim()
        ))
    }

    pub(crate) fn command(&self, program: &OsStr, policy: &Policy) -> Command {
        let mut command = Command::new(&self.path);
        command.arg("--die-with-parent");
        let root = if policy.write_elsewhere {
            "--bind"
        } else {
            "--ro-bind"
        };
        command.args([root, "/", "/", "--dev-bind", "/dev", "/dev"]);
        // Only what differs is mounted: fewer mount points, and a writable
        // directory inside another one can still be renamed.
        for (path, reach) in policy.changes() {
            match reach {
                Reach::Read => command.arg("--ro-bind").arg(path).arg(path),
                Reach::Write => command.arg("--bind").arg(path).arg(path),
                Reach::Hidden if path.is_dir() => {
                    // Execute-only when something inside can be read, so the
                    // command can still reach it.
                    let inside = policy
                        .paths
                        .iter()
                        .any(|(entry, reach)| *reach > Reach::Hidden && entry.starts_with(path));
                    let perms = if inside { "0111" } else { "0000" };
                    command.args(["--perms", perms, "--tmpfs"]).arg(path)
                }
                Reach::Hidden => command.arg("--ro-bind").arg("/dev/null").arg(path),
            };
        }
        command.arg("--").arg(program);
        command
    }
}
