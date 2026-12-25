//! Output to the terminal that does not wait forever for it.
//!
//! A terminal can stop taking output without closing, as when the network
//! under an SSH session drops. Writing to standard output then blocks until
//! it goes on, which may be never. A program that has other things to do calls
//! [`open`] and writes to [`Output`] instead.

use std::io::{self, Write};

/// Writes to the terminal on standard output. After [`open`], a terminal that
/// takes nothing for a while is [`stalled`], and output to it is dropped.
///
/// Unbuffered: every write is a system call, so wrap it in a
/// [`BufWriter`](io::BufWriter) for many small writes.
#[derive(Clone, Copy, Debug, Default)]
pub struct Output;

#[cfg(unix)]
mod own {
    use std::fs::File;
    use std::io::{self, Write};
    use std::os::fd::AsRawFd;
    use std::sync::{Mutex, MutexGuard, PoisonError};
    use std::time::Duration;

    /// Longer than a slow connection pauses, and short enough for whoever
    /// waits for the program meanwhile.
    const PATIENCE: Duration = Duration::from_secs(2);

    /// Ends an escape sequence that was cut off, of whatever kind.
    const CANCEL: &[u8] = b"\x18\x1b\\";

    pub(super) struct Terminal {
        file: File,
        stalled: bool,
    }

    static TERMINAL: Mutex<Option<Terminal>> = Mutex::new(None);

    pub(super) fn terminal() -> MutexGuard<'static, Option<Terminal>> {
        TERMINAL.lock().unwrap_or_else(PoisonError::into_inner)
    }

    impl Terminal {
        /// Opens the terminal once more, since not blocking applies to
        /// everyone who shares a descriptor, such as the shell.
        pub fn open() -> io::Result<Self> {
            Ok(Self {
                file: crate::tty::open(libc::O_WRONLY | libc::O_NONBLOCK)?,
                stalled: false,
            })
        }

        pub fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            loop {
                if self.stalled {
                    return Ok(bytes.len());
                }
                match self.file.write(bytes) {
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        self.stalled = !self.takes_output(PATIENCE)?;
                    }
                    written => return written,
                }
            }
        }

        pub fn stalled(&self) -> bool {
            self.stalled
        }

        pub fn resume(&mut self) -> bool {
            if self.stalled && self.takes_output(Duration::ZERO).unwrap_or(false) {
                self.stalled = false;
                let _ = self.write(CANCEL);
            }
            !self.stalled
        }

        fn takes_output(&self, wait: Duration) -> io::Result<bool> {
            let mut ready = libc::pollfd {
                fd: self.file.as_raw_fd(),
                events: libc::POLLOUT,
                revents: 0,
            };
            // SAFETY: `ready` is one valid entry.
            match unsafe { libc::poll(&mut ready, 1, wait.as_millis() as libc::c_int) } {
                0 => Ok(false),
                // A terminal that is gone counts too: writing says so.
                1.. => Ok(true),
                _ => match io::Error::last_os_error() {
                    error if error.kind() == io::ErrorKind::Interrupted => Ok(true),
                    error => Err(error),
                },
            }
        }
    }
}

/// Stop waiting for the terminal that is on standard output now. Without
/// access to its device, [`Output`] writes to standard output as before.
pub fn open() {
    let _ = io::stdout().flush();
    #[cfg(unix)]
    {
        *own::terminal() = own::Terminal::open().ok();
    }
}

/// Write to standard output again. Returns whether the terminal took
/// everything until now.
pub fn close() -> bool {
    #[cfg(unix)]
    {
        !own::terminal()
            .take()
            .is_some_and(|terminal| terminal.stalled())
    }
    #[cfg(not(unix))]
    true
}

/// Whether the terminal stopped taking output.
pub fn stalled() -> bool {
    #[cfg(unix)]
    {
        own::terminal().as_ref().is_some_and(own::Terminal::stalled)
    }
    #[cfg(not(unix))]
    false
}

/// Whether the terminal takes output, looking again if it had stalled. It
/// missed output if it had, so the caller has to draw everything.
pub fn resume() -> bool {
    #[cfg(unix)]
    {
        own::terminal().as_mut().is_none_or(own::Terminal::resume)
    }
    #[cfg(not(unix))]
    true
}

impl Write for Output {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        #[cfg(unix)]
        if let Some(terminal) = own::terminal().as_mut() {
            return terminal.write(bytes);
        }
        io::stdout().write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        #[cfg(unix)]
        if own::terminal().is_some() {
            return Ok(());
        }
        io::stdout().flush()
    }
}
