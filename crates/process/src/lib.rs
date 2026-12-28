//! How smelt starts processes that must not share its terminal, and those that
//! outlive it.

pub mod scope;

use std::ffi::OsStr;
use std::process::Command;

/// Configure a command so its child has no controlling terminal on Unix.
///
/// The child starts as a new session leader. Interactive programs that try to
/// open `/dev/tty` fail instead of taking over smelt's terminal while the tool
/// waits on captured pipes. This is a no-op on non-Unix platforms.
#[cfg_attr(not(unix), allow(unused_variables))]
pub fn without_controlling_terminal(command: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: the hook runs in the forked child before exec. It only calls
        // async-signal-safe `setsid` and builds an `io::Error` on failure.
        unsafe {
            command.pre_exec(|| match libc::setsid() {
                -1 => Err(std::io::Error::last_os_error()),
                _ => Ok(()),
            });
        }
    }
}

/// A command for a process that belongs to nobody: it outlives its starter, and
/// a shell job that starts it neither waits for it nor ends it.
///
/// The spawned child keeps its process ID and leads its process group. Another
/// program may run `program`, so `/proc/self` in it does not mean the caller.
pub async fn detached(program: impl AsRef<OsStr>) -> Command {
    let mut command = match scope::leave_job().await {
        Some(mut command) => {
            command.arg(program);
            command
        }
        None => Command::new(program),
    };
    without_controlling_terminal(&mut command);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        // The process gets a console that nobody sees, which the commands it
        // runs share instead of opening windows of their own.
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    }
    command
}
