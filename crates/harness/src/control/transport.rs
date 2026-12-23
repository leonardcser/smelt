//! Accepts local controllers over a Unix socket only this user can open.
use smelt_control::public_status::control_path;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use tokio::net::{UnixListener, UnixStream};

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
