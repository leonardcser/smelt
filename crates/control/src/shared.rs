//! Connections to a machine that every `ssh` of smelt shares, so only the first
//! one has to log in.
//!
//! A machine gets two: a program that prints a lot fills its connection, and
//! must not hold up the sessions.
use crate::public_status::control_dir;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::process::{Command, Stdio};

/// What a connection is for.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Lane {
    Sessions,
    Programs,
}

/// How many seconds a connection stays open after its last use.
const PERSIST: u32 = 60;
/// A Unix socket cannot have a longer path on some systems. `ssh` adds 17
/// characters while it opens one.
const LONGEST: usize = 103 - 17;

/// The `ssh` options that share the connection to `destination`, or none if its
/// user has it shared already.
pub(crate) fn options(lane: Lane, destination: &str) -> Vec<String> {
    let Some(path) = path(lane, destination).filter(|_| !is_shared(destination)) else {
        return Vec::new();
    };
    let options = [
        "ControlMaster=auto".to_owned(),
        format!("ControlPersist={PERSIST}"),
        // A `%` starts a name for `ssh` to fill in.
        format!("ControlPath={}", path.replace('%', "%%")),
        // Whoever opens it does so for all of them. One that went silent ends,
        // so it can open again.
        "ServerAliveInterval=5".to_owned(),
    ];
    // Sessions send text. Programs send little, and wait for each key.
    let compress = (lane == Lane::Sessions).then(|| "Compression=yes".to_owned());
    let options = options.into_iter().chain(compress);
    options
        .flat_map(|option| ["-o".to_owned(), option])
        .collect()
}

/// Whoever reaches the socket can use the machine, so it is where sandboxed
/// commands cannot see it.
fn path(lane: Lane, destination: &str) -> Option<String> {
    let mut hasher = DefaultHasher::new();
    destination.hash(&mut hasher);
    let lane = match lane {
        Lane::Sessions => 's',
        Lane::Programs => 'p',
    };
    let name = format!("ssh-{:012x}{lane}", hasher.finish() >> 16);
    let path = control_dir().ok()?.join(name).into_os_string();
    path.into_string().ok().filter(|path| path.len() <= LONGEST)
}

/// Whether the config of the user says how to share it, such as to log in only
/// once with a second factor.
fn is_shared(destination: &str) -> bool {
    let config = Command::new("ssh")
        .args(["-G", "--", destination])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    config.is_ok_and(|config| {
        let config = String::from_utf8_lossy(&config.stdout);
        let mut paths = config
            .lines()
            .filter_map(|line| line.strip_prefix("controlpath "));
        paths.any(|path| path != "none")
    })
}
