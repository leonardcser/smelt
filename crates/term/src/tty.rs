//! The terminal on standard input and output, by its descriptors alone: the
//! process need not have a controlling terminal, and another terminal can take
//! their place while it runs.

use std::io;

pub use crossterm::terminal::WindowSize;

/// Raw mode, with what it takes to leave it again.
#[derive(Clone, Copy)]
pub(crate) struct RawMode {
    #[cfg(unix)]
    saved: libc::termios,
}

#[cfg(unix)]
impl RawMode {
    /// The modes in use, and what it takes to return to them.
    pub(crate) fn current() -> io::Result<Self> {
        // SAFETY: a zeroed `termios` is a valid target for `tcgetattr`, which
        // fills it before anything reads it.
        let saved = unsafe {
            let mut current: libc::termios = std::mem::zeroed();
            check(libc::tcgetattr(descriptor()?, &mut current))?;
            current
        };
        Ok(Self { saved })
    }

    pub(crate) fn enter() -> io::Result<Self> {
        let current = Self::current()?;
        let mut raw = current.saved;
        // SAFETY: both calls take a `termios` that `tcgetattr` filled.
        unsafe {
            libc::cfmakeraw(&mut raw);
            check(libc::tcsetattr(descriptor()?, libc::TCSANOW, &raw))?;
        }
        Ok(current)
    }

    pub(crate) fn leave(self) -> io::Result<()> {
        // SAFETY: `saved` was filled by `tcgetattr`.
        check(unsafe { libc::tcsetattr(descriptor()?, libc::TCSANOW, &self.saved) })
    }
}

#[cfg(not(unix))]
impl RawMode {
    pub(crate) fn enter() -> io::Result<Self> {
        crossterm::terminal::enable_raw_mode()?;
        Ok(Self {})
    }

    pub(crate) fn leave(self) -> io::Result<()> {
        crossterm::terminal::disable_raw_mode()
    }
}

/// The size of the terminal in cells, and in pixels where it reports them.
#[cfg(unix)]
pub fn window_size() -> io::Result<WindowSize> {
    // SAFETY: a zeroed `winsize` is a valid target for `TIOCGWINSZ`.
    let size = unsafe {
        let mut size: libc::winsize = std::mem::zeroed();
        check(libc::ioctl(descriptor()?, libc::TIOCGWINSZ, &mut size))?;
        size
    };
    Ok(WindowSize {
        rows: size.ws_row,
        columns: size.ws_col,
        width: size.ws_xpixel,
        height: size.ws_ypixel,
    })
}

#[cfg(not(unix))]
pub fn window_size() -> io::Result<WindowSize> {
    crossterm::terminal::window_size()
}

/// The size of the terminal as columns and rows. Fails without a terminal, or
/// on one that does not know its size.
pub fn size() -> io::Result<(u16, u16)> {
    #[cfg(unix)]
    {
        let size = window_size()?;
        if size.columns == 0 || size.rows == 0 {
            return Err(io::Error::other("the terminal reports no size"));
        }
        Ok((size.columns, size.rows))
    }
    #[cfg(not(unix))]
    crossterm::terminal::size()
}

/// Opens the device of the terminal on standard output or error, whichever is
/// one, with the `open` flags `access`. Unlike `/dev/tty`, it does not depend
/// on the terminal that a process belongs to.
#[cfg(unix)]
pub fn open(access: libc::c_int) -> io::Result<std::fs::File> {
    use std::os::fd::{AsRawFd, FromRawFd};
    let terminal = [libc::STDOUT_FILENO, libc::STDERR_FILENO]
        .into_iter()
        // SAFETY: `isatty` accepts any descriptor.
        .find(|fd| unsafe { libc::isatty(*fd) } == 1)
        .ok_or_else(|| io::Error::from_raw_os_error(libc::ENOTTY))?;
    let device = |fd| {
        // SAFETY: a zeroed `stat` is a valid target for `fstat`.
        unsafe {
            let mut stat: libc::stat = std::mem::zeroed();
            check(libc::fstat(fd, &mut stat))?;
            io::Result::Ok(stat.st_rdev)
        }
    };
    let mut name = [0 as libc::c_char; 1024];
    let flags = access | libc::O_NOCTTY | libc::O_CLOEXEC;
    // SAFETY: `ttyname_r` gets the size of `name` and ends it with a nul. The
    // opened descriptor is new and owned here.
    let file = unsafe {
        match libc::ttyname_r(terminal, name.as_mut_ptr(), name.len()) {
            0 => {}
            error => return Err(io::Error::from_raw_os_error(error)),
        }
        let fd = libc::open(name.as_ptr(), flags);
        check(fd)?;
        std::fs::File::from_raw_fd(fd)
    };
    // In a container, the name can be that of another terminal.
    if device(file.as_raw_fd())? != device(terminal)? {
        return Err(io::ErrorKind::NotFound.into());
    }
    Ok(file)
}

/// Standard output or input, whichever is a terminal: either may be a pipe.
#[cfg(unix)]
fn descriptor() -> io::Result<libc::c_int> {
    [libc::STDOUT_FILENO, libc::STDIN_FILENO]
        .into_iter()
        // SAFETY: `isatty` accepts any descriptor.
        .find(|fd| unsafe { libc::isatty(*fd) } == 1)
        .ok_or_else(|| io::Error::from_raw_os_error(libc::ENOTTY))
}

#[cfg(unix)]
fn check(result: libc::c_int) -> io::Result<()> {
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
