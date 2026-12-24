//! Accepts local controllers over a Unix socket only this user can open.
use smelt_control::public_status::control_path;
use smelt_control::window::{self, Attach, Terminal, Window};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::time::Duration;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::mpsc;
use tokio::time::timeout;

/// A window that asked to show the session, and where the session takes it.
pub(super) type Joining = (Attach, mpsc::UnboundedSender<Window>);

pub(super) struct Acceptor(UnixListener);

/// Listens at this process's control path, which the caller removes.
pub(super) fn bind() -> std::io::Result<(PathBuf, Acceptor)> {
    let path = control_path(std::process::id())?;
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    Ok((path, Acceptor(listener)))
}

impl Acceptor {
    pub(super) async fn accept(&self) -> std::io::Result<UnixStream> {
        self.0.accept().await.map(|(stream, _)| stream)
    }
}

/// Takes the terminal at the other end and hands it to the session.
pub(super) async fn join(stream: UnixStream, (attach, windows): Joining) -> Result<(), String> {
    let stdio = timeout(Duration::from_secs(5), window::receive_stdio(&stream))
        .await
        .map_err(|_| "window timeout")?
        .map_err(|error| error.to_string())?;
    let window = Window {
        link: stream.into_std().map_err(|error| error.to_string())?,
        pid: attach.pid,
        terminal: Some(Terminal {
            stdio,
            env: attach.env,
        }),
    };
    windows
        .send(window)
        .map_err(|_| "session closed".to_string())
}
