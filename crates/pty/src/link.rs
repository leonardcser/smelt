//! A terminal that another process shows: what the two send each other.
//!
//! The process with the program parses all output too, so it answers the
//! program's queries and knows the screen for whoever attaches later. The other
//! one gets that screen, then the output itself.

use std::future::pending;
use std::io::{self, ErrorKind};
use std::sync::{Arc, MutexGuard};

use smelt_style::palette::{self, Palette};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::screen::{News, Screen};
use crate::{at, lock, Exit, Input, Outer, Redraw, Shared, Size, REPORT_GAP};

/// Both sides send it first. They must agree.
const VERSION: u8 = 1;
/// No message is larger, so a stream of something else is noticed.
const MAX_MESSAGE: usize = 256 * 1024 * 1024;
/// How many pieces of output wait for a slow client before it gets the screen
/// as it is then instead.
const PENDING: usize = 256;

/// What a client is told.
#[derive(Clone)]
pub(crate) enum Told {
    Output(Arc<[u8]>),
    Size(Size),
    Exited(Exit),
}

const SCREEN: u8 = 0;
const OUTPUT: u8 = 1;
const SIZE: u8 = 2;
const EXITED: u8 = 3;

/// The foreground, the background and 16 more colors.
const PALETTE_BYTES: usize = 18 * 3;

const INPUT: u8 = 0;
const RESIZE: u8 = 1;
const STOP: u8 = 2;
const OUTER: u8 = 3;

impl Shared {
    /// Tells every client. The caller holds the screen, so nobody attaches
    /// between a change of it and the message.
    pub(crate) fn tell(&self, _: &MutexGuard<'_, Screen>, told: impl FnOnce() -> Told) {
        let mut clients = lock(&self.clients);
        if !clients.is_empty() {
            let told = told();
            // One that is behind loses its channel and starts over.
            clients.retain(|client| client.try_send(told.clone()).is_ok());
        }
    }

    /// The screen, and what happens to it from now on.
    fn join(&self) -> (Size, Vec<u8>, mpsc::Receiver<Told>) {
        let (client, told) = mpsc::channel(PENDING);
        let mut screen = self.screen();
        let restored = screen.restore();
        if let Some(exit) = lock(&self.exit).clone() {
            let _ = client.try_send(Told::Exited(exit));
        }
        lock(&self.clients).push(client);
        (screen.size(), restored, told)
    }
}

/// Shows the terminal to the client at the end of `stream` until it leaves.
pub(crate) async fn serve(
    shared: &Shared,
    input: &mpsc::UnboundedSender<Input>,
    stream: impl AsyncRead + AsyncWrite + Unpin,
) -> io::Result<()> {
    let (mut reader, mut writer) = tokio::io::split(stream);
    writer.write_all(&[VERSION]).await?;
    writer.flush().await?;
    agree(&mut reader).await?;
    let told = async {
        loop {
            let (size, restored, mut told) = shared.join();
            let mut screen = size_bytes(size).to_vec();
            screen.extend(restored);
            send(&mut writer, SCREEN, &screen).await?;
            while let Some(told) = told.recv().await {
                match told {
                    Told::Output(bytes) => send(&mut writer, OUTPUT, &bytes).await?,
                    Told::Size(size) => send(&mut writer, SIZE, &size_bytes(size)).await?,
                    Told::Exited(exit) => {
                        send(&mut writer, EXITED, &exit_bytes(&exit)).await?;
                        // Nothing follows. The client leaves when it wants.
                        return pending::<io::Result<()>>().await;
                    }
                }
            }
        }
    };
    let heard = async {
        // The size of the client that is used is the one that counts.
        let mut own = None;
        while let Some((kind, bytes)) = receive(&mut reader).await? {
            match kind {
                INPUT => {
                    if let Some(size) = own {
                        shared.resize(size, input);
                    }
                    let _ = input.send(Input::Write(bytes));
                }
                RESIZE => {
                    let size = read_size(&bytes)?;
                    own = Some(size);
                    shared.resize(size, input);
                }
                STOP => {
                    let _ = input.send(Input::Stop);
                }
                OUTER => *lock(&shared.outer) = Some(read_outer(&bytes)?),
                _ => return Err(garbled()),
            }
        }
        Ok(())
    };
    tokio::select! {
        result = heard => result,
        result = told => result,
    }
}

/// Shows here what [`serve`] serves at the other end of `stream`.
pub(crate) async fn attach(
    stream: impl AsyncRead + AsyncWrite + Unpin,
    shared: &Shared,
    inputs: mpsc::UnboundedReceiver<Input>,
) -> Exit {
    match follow(stream, shared, inputs).await {
        Ok(exit) => exit,
        Err(error) if error.kind() == ErrorKind::InvalidData => Exit::Failed(error.to_string()),
        Err(_) => Exit::Lost,
    }
}

async fn follow(
    stream: impl AsyncRead + AsyncWrite + Unpin,
    shared: &Shared,
    mut inputs: mpsc::UnboundedReceiver<Input>,
) -> io::Result<Exit> {
    let (mut reader, mut writer) = tokio::io::split(stream);
    let told = async {
        agree(&mut reader).await?;
        let mut news = News::default();
        let mut report_at = Instant::now();
        // Reads ahead of what is shown, so waiting for it can be interrupted.
        let (arrived, mut arrivals) = mpsc::channel(16);
        let read = async move {
            while let Some(message) = receive(&mut reader).await.transpose() {
                let last = message.is_err();
                if arrived.send(message).await.is_err() || last {
                    break;
                }
            }
        };
        let show = async {
            loop {
                let flush_at = shared.screen().flush_at().map(Instant::from);
                tokio::select! {
                    message = arrivals.recv() => match message.transpose()? {
                        None => return Err(ErrorKind::UnexpectedEof.into()),
                        Some((SCREEN, bytes)) => {
                            let (size, restored) = bytes.split_at_checked(4).ok_or_else(garbled)?;
                            shared.replace(read_size(size)?, restored, &mut news);
                        }
                        // The process with the program answers it.
                        Some((OUTPUT, bytes)) => drop(shared.receive(&bytes, &mut news)),
                        Some((SIZE, bytes)) => {
                            let size = read_size(&bytes)?;
                            let mut screen = shared.screen();
                            screen.resize(size);
                            if *lock(&shared.size) == Some(size) {
                                *lock(&shared.redraw) = Redraw::Awaited;
                            }
                            drop(screen);
                            shared.mark_changed();
                        }
                        Some((EXITED, bytes)) => {
                            shared.report(&mut news);
                            return read_exit(&bytes);
                        }
                        Some(_) => return Err(garbled()),
                    },
                    () = at(flush_at) => drop(shared.flush(&mut news)),
                    () = at((!news.is_empty()).then_some(report_at)) => {
                        shared.report(&mut news);
                        report_at = Instant::now() + REPORT_GAP;
                    }
                }
            }
        };
        // What arrived before the end of the connection still counts.
        let read = async {
            read.await;
            pending().await
        };
        tokio::select! {
            exit = show => exit,
            exit = read => exit,
        }
    };
    let typed = async {
        writer.write_all(&[VERSION]).await?;
        let outer = lock(&shared.outer).unwrap_or_else(Outer::here);
        send(&mut writer, OUTER, &outer_bytes(&outer)).await?;
        while let Some(input) = inputs.recv().await {
            match input {
                Input::Write(bytes) => send(&mut writer, INPUT, &bytes).await?,
                Input::Resize(size) => send(&mut writer, RESIZE, &size_bytes(size)).await?,
                Input::Stop => send(&mut writer, STOP, &[]).await?,
            }
        }
        // Nobody shows it here any more. The program goes on.
        Ok(Exit::Lost)
    };
    let typed = async {
        match typed.await {
            Ok(exit) => Ok(exit),
            // What the other side said before it was gone may still arrive.
            Err::<_, io::Error>(_) => pending().await,
        }
    };
    tokio::select! {
        exit = told => exit,
        exit = typed => exit,
    }
}

async fn agree(reader: &mut (impl AsyncRead + Unpin)) -> io::Result<()> {
    match reader.read_u8().await? {
        VERSION => Ok(()),
        _ => Err(io::Error::new(
            ErrorKind::InvalidData,
            "the other side runs another version",
        )),
    }
}

async fn send(writer: &mut (impl AsyncWrite + Unpin), kind: u8, bytes: &[u8]) -> io::Result<()> {
    let mut message = Vec::with_capacity(bytes.len() + 5);
    message.push(kind);
    message.extend((bytes.len() as u32).to_le_bytes());
    message.extend(bytes);
    writer.write_all(&message).await?;
    writer.flush().await
}

/// The next message, or `None` once the other side is gone.
async fn receive(reader: &mut (impl AsyncRead + Unpin)) -> io::Result<Option<(u8, Vec<u8>)>> {
    let kind = match reader.read_u8().await {
        Err(error) if error.kind() == ErrorKind::UnexpectedEof => return Ok(None),
        kind => kind?,
    };
    let length = reader.read_u32_le().await? as usize;
    if length > MAX_MESSAGE {
        return Err(garbled());
    }
    let mut bytes = vec![0; length];
    reader.read_exact(&mut bytes).await?;
    Ok(Some((kind, bytes)))
}

fn garbled() -> io::Error {
    io::Error::new(ErrorKind::InvalidData, "the other side sent garbage")
}

fn size_bytes(size: Size) -> [u8; 4] {
    let [[a, b], [c, d]] = [size.columns.to_le_bytes(), size.rows.to_le_bytes()];
    [a, b, c, d]
}

fn read_size(bytes: &[u8]) -> io::Result<Size> {
    let &[a, b, c, d] = bytes else {
        return Err(garbled());
    };
    let size = Size {
        columns: u16::from_le_bytes([a, b]),
        rows: u16::from_le_bytes([c, d]),
    };
    let shows = size.columns > 0 && size.rows > 0;
    shows.then_some(size).ok_or_else(garbled)
}

/// The colors, then the size of a cell for a terminal that shows images. One
/// that ends before that size shows none.
fn outer_bytes(Outer { palette, cell }: &Outer) -> Vec<u8> {
    let colors = [palette.fg, palette.bg].into_iter().chain(palette.ansi);
    let mut bytes: Vec<u8> = colors.flat_map(|(r, g, b)| [r, g, b]).collect();
    if let Some((width, height)) = cell {
        bytes.extend(width.to_le_bytes());
        bytes.extend(height.to_le_bytes());
    }
    bytes
}

fn read_outer(bytes: &[u8]) -> io::Result<Outer> {
    let (colors, cell) = bytes.split_at_checked(PALETTE_BYTES).ok_or_else(garbled)?;
    let cell = match cell {
        [] => None,
        &[a, b, c, d, e, f, g, h] => Some((
            u32::from_le_bytes([a, b, c, d]),
            u32::from_le_bytes([e, f, g, h]),
        )),
        _ => return Err(garbled()),
    };
    let mut colors = colors.chunks_exact(3).map(|rgb| (rgb[0], rgb[1], rgb[2]));
    let mut color = || colors.next().ok_or_else(garbled);
    let mut palette = Palette {
        fg: color()?,
        bg: color()?,
        ansi: palette::XTERM_ANSI,
    };
    for slot in &mut palette.ansi {
        *slot = color()?;
    }
    Ok(Outer { palette, cell })
}

fn exit_bytes(exit: &Exit) -> Vec<u8> {
    let (kind, bytes) = match exit {
        Exit::Code(code) => (0, code.to_le_bytes().to_vec()),
        Exit::Signal(signal) => (1, signal.to_le_bytes().to_vec()),
        Exit::Failed(error) => (2, error.clone().into_bytes()),
        Exit::Lost => (3, Vec::new()),
    };
    std::iter::once(kind).chain(bytes).collect()
}

fn read_exit(bytes: &[u8]) -> io::Result<Exit> {
    let (kind, bytes) = bytes.split_first().ok_or_else(garbled)?;
    let number = || bytes.try_into().map(i32::from_le_bytes);
    Ok(match kind {
        0 => Exit::Code(number().map_err(|_| garbled())?),
        1 => Exit::Signal(number().map_err(|_| garbled())?),
        2 => Exit::Failed(String::from_utf8_lossy(bytes).into_owned()),
        _ => Exit::Lost,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Terminal;

    #[tokio::test]
    async fn what_a_server_said_before_it_left_still_counts() {
        let (here, mut there) = tokio::io::duplex(4096);
        let size = Size {
            columns: 20,
            rows: 5,
        };
        there.write_all(&[VERSION]).await.unwrap();
        send(&mut there, SCREEN, &size_bytes(size)).await.unwrap();
        send(&mut there, OUTPUT, b"last words").await.unwrap();
        send(&mut there, EXITED, &exit_bytes(&Exit::Code(3)))
            .await
            .unwrap();
        drop(there);
        let (ended, mut end) = mpsc::unbounded_channel();
        let terminal = Terminal::attach(here, move |event| {
            if event == crate::Event::Exited {
                let _ = ended.send(());
            }
        });
        end.recv().await.unwrap();
        assert_eq!(terminal.exit(), Some(Exit::Code(3)));
        assert_eq!(terminal.snapshot().text().trim_end(), "last words");
    }
}
