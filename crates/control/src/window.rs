//! A window is the terminal that shows a session, held by a process of its
//! own: the session runs apart from every terminal, so windows can come and go.
//!
//! A socket links the two. The window process passes its terminal over it and
//! the session draws there itself. What only a process that belongs to the
//! terminal can do, such as noticing that it closed or running an editor in
//! it, the window process does. The two may be different versions of smelt, so
//! each ignores messages it does not know.

use crate::terminal_command::{Finished, TerminalCommand};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use smelt_jsonrpc::ndjson::{Frame, FrameReader};
use std::io::{self, Write};
use std::marker::PhantomData;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;
use tokio::io::{BufReader, Interest};
use tokio::sync::mpsc;

/// Names the link that a session inherits, as `<descriptor>:<window pid>`.
const LINK_ENV: &str = "SMELT_WINDOW";

/// How long a full link may take nothing.
const SEND_TIMEOUT: Duration = Duration::from_secs(5);

/// What the session tells its window.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "message", rename_all = "snake_case")]
pub enum FromSession {
    /// The session takes the terminal.
    Ready,
    /// The terminal is as it was before [`FromSession::Ready`]. Without this
    /// the window has to restore it.
    Released,
    /// The session works in this directory. Terminals open new panes and tabs
    /// where the process they run is.
    Moved { cwd: PathBuf },
    /// Run a command in the terminal and answer with [`FromWindow::Ran`].
    Run(TerminalCommand),
    /// The session goes on without this window.
    Detached {
        /// Shown on the terminal.
        reason: String,
    },
    /// Show this session instead. One that does not run starts with `args`.
    Switch { session: String, args: Vec<String> },
    /// The session ended.
    Ended { code: i32 },
}

/// What the window tells its session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "message", rename_all = "snake_case")]
pub enum FromWindow {
    Resized,
    /// The terminal closed.
    Closed,
    /// A signal asks the session to end.
    Terminate,
    Ran {
        result: Result<Finished, String>,
    },
}

/// Asks a running session to use another terminal.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Attach {
    /// The process that holds the terminal.
    pub pid: u32,
    pub env: Vec<(String, String)>,
}

/// A window on its way to the session that will use it.
pub struct Window {
    pub link: UnixStream,
    pub pid: u32,
    /// The terminal of a window that joins a running session. A session that
    /// starts in one has it already.
    pub terminal: Option<Terminal>,
}

pub struct Terminal {
    /// Standard input, output and error.
    pub stdio: [OwnedFd; 3],
    pub env: Vec<(String, String)>,
}

impl Window {
    /// The window that whoever started this process holds. Call it before any
    /// thread runs, since it takes the link out of the environment.
    pub fn inherited() -> Option<Self> {
        let value = std::env::var(LINK_ENV).ok()?;
        std::env::remove_var(LINK_ENV);
        let (fd, pid) = value.split_once(':')?;
        let (fd, pid) = (fd.parse::<RawFd>().ok()?, pid.parse().ok()?);
        // SAFETY: `fcntl` accepts any number, and fails for one that is not open.
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return None;
        }
        Some(Self {
            // SAFETY: the descriptor is open, and only this process was told
            // of it.
            link: unsafe { UnixStream::from_raw_fd(fd) },
            pid,
            terminal: None,
        })
    }

    /// Whether the window is still there.
    pub fn is_open(&self) -> bool {
        let mut byte = 0u8;
        // SAFETY: `byte` has room for the one byte asked for.
        let read = unsafe {
            libc::recv(
                self.link.as_raw_fd(),
                (&raw mut byte).cast(),
                1,
                libc::MSG_PEEK | libc::MSG_DONTWAIT,
            )
        };
        read != 0
    }

    /// Show another session instead of the one this process would run.
    pub fn switch(mut self, session: String, args: Vec<String>) -> io::Result<()> {
        let mut line = serde_json::to_vec(&FromSession::Switch { session, args })?;
        line.push(b'\n');
        self.link.write_all(&line)
    }

    /// Let the process that `command` starts, or that replaces this one,
    /// inherit the window of `pid`. `link` must stay open until then.
    pub fn pass(command: &mut std::process::Command, link: &impl AsRawFd, pid: u32) {
        use std::os::unix::process::CommandExt;
        let fd = link.as_raw_fd();
        command.env(LINK_ENV, format!("{fd}:{pid}"));
        // SAFETY: the hook only calls `fcntl`, which is async-signal-safe.
        unsafe {
            command.pre_exec(move || match libc::fcntl(fd, libc::F_SETFD, 0) {
                -1 => Err(io::Error::last_os_error()),
                _ => Ok(()),
            });
        }
    }
}

/// One end of the link: sends `Out` and receives `In`.
pub struct Link<Out, In> {
    writer: UnixStream,
    inbox: mpsc::UnboundedReceiver<In>,
    reader: tokio::task::JoinHandle<()>,
    _out: PhantomData<fn(Out)>,
}

impl<Out: Serialize, In: DeserializeOwned + Send + 'static> Link<Out, In> {
    pub fn new(stream: UnixStream) -> io::Result<Self> {
        stream.set_nonblocking(true)?;
        let writer = stream.try_clone()?;
        let input = tokio::net::UnixStream::from_std(stream)?;
        let (tx, inbox) = mpsc::unbounded_channel();
        let reader = tokio::spawn(async move {
            let mut reader = FrameReader::new("window link", BufReader::new(input));
            while let Ok(Some(frame)) = reader.read().await {
                let Frame::Json(value) = frame else { continue };
                if let Ok(message) = serde_json::from_value(value) {
                    if tx.send(message).is_err() {
                        break;
                    }
                }
            }
        });
        Ok(Self {
            writer,
            inbox,
            reader,
            _out: PhantomData,
        })
    }

    /// Returns once the socket took all of it, so the message arrives even if
    /// this process ends next. Fails when the other end is gone or does not
    /// read.
    pub fn send(&self, message: &Out) -> io::Result<()> {
        let mut line = serde_json::to_vec(message)?;
        line.push(b'\n');
        let mut rest = line.as_slice();
        while !rest.is_empty() {
            match (&self.writer).write(rest) {
                Ok(sent) => rest = &rest[sent..],
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    wait_for_room(&self.writer)?;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    /// `None` once the other end is gone.
    pub async fn receive(&mut self) -> Option<In> {
        self.inbox.recv().await
    }
}

impl<Out, In> Drop for Link<Out, In> {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

fn wait_for_room(stream: &UnixStream) -> io::Result<()> {
    let mut ready = libc::pollfd {
        fd: stream.as_raw_fd(),
        events: libc::POLLOUT,
        revents: 0,
    };
    // SAFETY: `ready` is one valid entry.
    match unsafe { libc::poll(&mut ready, 1, SEND_TIMEOUT.as_millis() as libc::c_int) } {
        0 => Err(io::ErrorKind::TimedOut.into()),
        -1 => match io::Error::last_os_error() {
            error if error.kind() == io::ErrorKind::Interrupted => Ok(()),
            error => Err(error),
        },
        _ => Ok(()),
    }
}

/// Passes this process's standard input, output and error over `stream`.
pub async fn send_stdio(stream: &tokio::net::UnixStream) -> io::Result<()> {
    let stdio = [libc::STDIN_FILENO, libc::STDOUT_FILENO, libc::STDERR_FILENO];
    stream
        .async_io(Interest::WRITABLE, || {
            exchange(stream.as_raw_fd(), |socket, message| {
                // SAFETY: `message` points at live buffers with room for three
                // descriptors, which is all this writes.
                unsafe {
                    let header = libc::CMSG_FIRSTHDR(message);
                    (*header).cmsg_level = libc::SOL_SOCKET;
                    (*header).cmsg_type = libc::SCM_RIGHTS;
                    (*header).cmsg_len = libc::CMSG_LEN(std::mem::size_of_val(&stdio) as u32) as _;
                    std::ptr::copy_nonoverlapping(
                        stdio.as_ptr().cast::<u8>(),
                        libc::CMSG_DATA(header),
                        std::mem::size_of_val(&stdio),
                    );
                    check(libc::sendmsg(socket, message, 0))
                }
            })
        })
        .await
        .map(drop)
}

/// Keeps the descriptors out of a process that another thread starts just now.
/// Where the flag does not exist, they are marked right after.
#[cfg(any(target_os = "linux", target_os = "android"))]
const RECEIVE_FLAGS: libc::c_int = libc::MSG_CMSG_CLOEXEC;
#[cfg(not(any(target_os = "linux", target_os = "android")))]
const RECEIVE_FLAGS: libc::c_int = 0;

/// Takes what [`send_stdio`] passed.
pub async fn receive_stdio(stream: &tokio::net::UnixStream) -> io::Result<[OwnedFd; 3]> {
    stream
        .async_io(Interest::READABLE, || {
            exchange(stream.as_raw_fd(), |socket, message| {
                // SAFETY: as in `send_stdio`. The kernel writes at most the
                // space that `message` names, and every descriptor it passes
                // is new and owned here.
                unsafe {
                    if check(libc::recvmsg(socket, message, RECEIVE_FLAGS))? == 0 {
                        return Err(io::ErrorKind::UnexpectedEof.into());
                    }
                    let header = libc::CMSG_FIRSTHDR(message);
                    if header.is_null() || (*header).cmsg_type != libc::SCM_RIGHTS {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                    let bytes = (*header).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
                    let passed = (0..bytes / std::mem::size_of::<RawFd>()).map(|index| {
                        let fd = libc::CMSG_DATA(header)
                            .cast::<RawFd>()
                            .add(index)
                            .read_unaligned();
                        libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                        OwnedFd::from_raw_fd(fd)
                    });
                    <[OwnedFd; 3]>::try_from(passed.collect::<Vec<_>>())
                        .map_err(|_| io::ErrorKind::InvalidData.into())
                }
            })
        })
        .await
}

/// Runs `call` on `socket` with a one-byte message that has room for three
/// descriptors.
fn exchange<T>(
    socket: RawFd,
    call: impl FnOnce(RawFd, *mut libc::msghdr) -> io::Result<T>,
) -> io::Result<T> {
    let mut byte = [0u8; 1];
    let mut part = libc::iovec {
        iov_base: byte.as_mut_ptr().cast(),
        iov_len: byte.len(),
    };
    // Aligned for a control message header.
    let mut control = [0u64; 8];
    // SAFETY: `CMSG_SPACE` only computes a size.
    let space = unsafe { libc::CMSG_SPACE(std::mem::size_of::<[RawFd; 3]>() as u32) } as usize;
    debug_assert!(space <= std::mem::size_of_val(&control));
    // SAFETY: zeroes are a valid `msghdr` without parts.
    let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
    message.msg_iov = &mut part;
    message.msg_iovlen = 1;
    message.msg_control = control.as_mut_ptr().cast();
    message.msg_controllen = space as _;
    call(socket, &mut message)
}

fn check(result: isize) -> io::Result<isize> {
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread")]
    async fn a_terminal_passes_between_processes_before_messages_follow() {
        let (window, session) = UnixStream::pair().unwrap();
        for stream in [&window, &session] {
            stream.set_nonblocking(true).unwrap();
        }
        let window = tokio::net::UnixStream::from_std(window).unwrap();
        let session = tokio::net::UnixStream::from_std(session).unwrap();
        let (sent, received) = tokio::join!(send_stdio(&window), receive_stdio(&session));
        sent.unwrap();
        let same = |fd: RawFd, passed: &OwnedFd| {
            let inode = |fd| unsafe {
                let mut stat: libc::stat = std::mem::zeroed();
                assert_eq!(libc::fstat(fd, &mut stat), 0);
                (stat.st_dev, stat.st_ino)
            };
            inode(fd) == inode(passed.as_raw_fd())
        };
        for (fd, passed) in received.unwrap().iter().enumerate() {
            assert!(same(fd as RawFd, passed));
        }

        let mut window = Link::<FromWindow, FromSession>::new(window.into_std().unwrap()).unwrap();
        let mut session =
            Link::<FromSession, FromWindow>::new(session.into_std().unwrap()).unwrap();
        window.send(&FromWindow::Resized).unwrap();
        assert_eq!(session.receive().await, Some(FromWindow::Resized));
        // More than the socket holds at once.
        let long = FromWindow::Ran {
            result: Err("x".repeat(4 * 1024 * 1024)),
        };
        window.send(&long).unwrap();
        assert_eq!(session.receive().await, Some(long));
        session.send(&FromSession::Ended { code: 3 }).unwrap();
        drop(session);
        assert_eq!(window.receive().await, Some(FromSession::Ended { code: 3 }));
        assert_eq!(window.receive().await, None);
    }
}
