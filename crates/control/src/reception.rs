//! The sockets where every smelt here finds the machines that connected.
use crate::public_status::control_dir;
use crate::GuestName;
use std::fs::{File, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{UnixListener, UnixStream};
use tokio::time::sleep;

/// How often to look whether another connection of the same machine ended.
const TAKE_OVER: Duration = Duration::from_millis(500);

/// Sandboxed commands cannot see the directory.
fn path(name: &GuestName, extension: &str) -> io::Result<PathBuf> {
    Ok(control_dir()?.join(format!("guest-{name}.{extension}")))
}

/// The machine that is here as `name`, if there is one.
pub(crate) async fn connect(name: &str) -> Option<(OwnedReadHalf, OwnedWriteHalf)> {
    let socket = path(&name.parse().ok()?, "sock").ok()?;
    Some(UnixStream::connect(socket).await.ok()?.into_split())
}

/// Whether a machine was here as `name` since this one started.
pub(crate) fn was_here(name: &str) -> bool {
    let name = name.parse::<GuestName>();
    name.is_ok_and(|name| path(&name, "lock").is_ok_and(|lock| lock.exists()))
}

/// Where one machine is found. Only the holder of the lock has the socket.
pub(crate) struct Reception {
    listener: UnixListener,
    socket: PathBuf,
    _lock: File,
}

impl Reception {
    /// Waits until no other connection has the name.
    pub(crate) async fn open(name: &GuestName) -> io::Result<Self> {
        let lock = File::create(path(name, "lock")?)?;
        while let Err(error) = lock.try_lock() {
            match error {
                TryLockError::WouldBlock => sleep(TAKE_OVER).await,
                TryLockError::Error(error) => return Err(error),
            }
        }
        let socket = path(name, "sock")?;
        remove(&socket)?;
        Ok(Self {
            listener: UnixListener::bind(&socket)?,
            socket,
            _lock: lock,
        })
    }

    /// The next smelt that wants to talk to the machine.
    pub(crate) async fn next(&self) -> io::Result<(OwnedReadHalf, OwnedWriteHalf)> {
        Ok(self.listener.accept().await?.0.into_split())
    }
}

impl Drop for Reception {
    fn drop(&mut self) {
        let _ = remove(&self.socket);
    }
}

fn remove(socket: &Path) -> io::Result<()> {
    match std::fs::remove_file(socket) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}
