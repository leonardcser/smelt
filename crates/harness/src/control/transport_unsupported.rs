//! Stands in for the local transport on platforms without one.
use std::path::PathBuf;
use tokio::io::DuplexStream;

/// No window can join here.
pub(super) enum Joining {}

/// Nothing can listen here.
pub(super) enum Acceptor {}

pub(super) fn bind() -> std::io::Result<(PathBuf, Acceptor)> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "local session control requires Unix",
    ))
}

impl Acceptor {
    pub(super) async fn accept(&self) -> std::io::Result<DuplexStream> {
        match *self {}
    }
}

pub(super) async fn join(_stream: DuplexStream, joining: Joining) -> Result<(), String> {
    match joining {}
}
