//! Use of a terminal that another process [serves](crate::Terminal::serve),
//! without showing it.
//!
//! Each call takes a connection of its own. None changes the size, the focus or
//! the colors of the terminal. All fail with [`ErrorKind::Unsupported`], and do
//! nothing, if the other process runs a smelt that speaks another version.

use std::fmt;
use std::io::{self, ErrorKind};

use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};

use crate::link;
use crate::screen::{Screen, Snapshot};
use crate::Exit;

/// The error inside an [`io::Error`] when output came faster than it was read,
/// so some is missing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lagged;

impl fmt::Display for Lagged {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the program wrote faster than its output was read")
    }
}

impl std::error::Error for Lagged {}

/// The scrollback and the screen as they are now, with blank rows at the end.
pub async fn snapshot(mut stream: impl AsyncRead + AsyncWrite + Unpin) -> io::Result<Snapshot> {
    ask(&mut stream, link::SNAPSHOT, &[]).await?;
    match answer(&mut stream).await? {
        (link::SCREEN, bytes) => {
            let (size, restored) = link::read_screen(&bytes)?;
            let mut screen = Screen::new();
            screen.resize(size);
            screen.receive(restored);
            Ok(screen.snapshot())
        }
        _ => Err(link::garbled()),
    }
}

/// Waits until the program ends, or tells how it ended.
pub async fn wait(mut stream: impl AsyncRead + AsyncWrite + Unpin) -> io::Result<Exit> {
    ask(&mut stream, link::WAIT, &[]).await?;
    match answer(&mut stream).await? {
        (link::EXITED, bytes) => link::read_exit(&bytes),
        _ => Err(link::garbled()),
    }
}

/// Copies the bytes that the program writes from now on to `writer`, until it
/// ends. Flushes `writer` once before any, when nothing is missed from then on.
/// Fails with [`Lagged`] once some are missing, after all that came before
/// those.
pub async fn follow(
    mut stream: impl AsyncRead + AsyncWrite + Unpin,
    mut writer: impl AsyncWrite + Unpin,
) -> io::Result<Exit> {
    ask(&mut stream, link::FOLLOW, &[]).await?;
    match answer(&mut stream).await? {
        (link::FOLLOWS, _) => writer.flush().await?,
        _ => return Err(link::garbled()),
    }
    loop {
        match answer(&mut stream).await? {
            (link::OUTPUT, bytes) => {
                writer.write_all(&bytes).await?;
                writer.flush().await?;
            }
            (link::EXITED, bytes) => return link::read_exit(&bytes),
            (link::LAGGED, _) => return Err(io::Error::other(Lagged)),
            _ => return Err(link::garbled()),
        }
    }
}

/// Sends bytes as if typed. Returns once the terminal of the program took them
/// all, which does not mean that the program read them.
///
/// Fails with [`ErrorKind::BrokenPipe`] if the program ended. Some or all of
/// the bytes may have been written after any error but
/// [`ErrorKind::Unsupported`]. Only the process that runs the program confirms
/// input: one that is itself attached to the terminal hangs up.
pub async fn send(mut stream: impl AsyncRead + AsyncWrite + Unpin, bytes: &[u8]) -> io::Result<()> {
    ask(&mut stream, link::WRITE, bytes).await?;
    match answer(&mut stream).await? {
        (link::WRITTEN, _) => Ok(()),
        (link::REFUSED, _) => Err(io::Error::new(
            ErrorKind::BrokenPipe,
            "the program takes no more input",
        )),
        _ => Err(link::garbled()),
    }
}

async fn ask(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    kind: u8,
    bytes: &[u8],
) -> io::Result<()> {
    link::greet(stream).await?;
    link::agree(stream).await?;
    link::send(stream, kind, bytes).await
}

async fn answer(stream: &mut (impl AsyncRead + Unpin)) -> io::Result<(u8, Vec<u8>)> {
    let message = link::receive(stream).await?;
    message.ok_or_else(|| ErrorKind::UnexpectedEof.into())
}
