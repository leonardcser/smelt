//! The terminal that shows the session. A session can start without one, lose
//! it, or move to another while it works.

#[cfg(unix)]
use std::collections::VecDeque;
use std::io;
use std::path::Path;

use crossterm::event::Event;
#[cfg(unix)]
use smelt_control::{
    terminal_command::{Finished, TerminalCommand},
    window::{FromSession, FromWindow, Link},
};
#[cfg(unix)]
use std::os::{fd::OwnedFd, unix::net::UnixStream};

use crate::program_resume::{self, ProgramResume};
use crate::term_input::{KittyProbe, TerminalInput, TerminalReplies, TerminalReply};
use crate::term_setup::TuiTerminal;
use crate::terminal_colors::ColorProbe;

#[cfg(unix)]
pub use smelt_control::window::Window;

/// The process itself holds the terminal.
#[cfg(not(unix))]
pub struct Window;

/// A terminal in use: its modes, its input and what smelt asked it.
pub(crate) struct Attachment {
    terminal: TuiTerminal,
    input: TerminalInput,
    replies: TerminalReplies,
    kitty: KittyProbe,
    pub(crate) colors: ColorProbe,
    program_resume: Option<ProgramResume>,
    answers_due: tokio::time::Instant,
    /// Restored after the terminal's modes.
    _stderr: StderrLog,
}

pub(crate) enum AttachmentEvent {
    Input(Event),
    Reply(TerminalReply),
    /// The terminal is gone.
    Closed,
}

impl Attachment {
    /// Take over the terminal on the standard streams. `pid` is the process
    /// that belongs to it, and `resume_token` lets the session tell it how to
    /// reopen the session.
    pub(crate) async fn claim(
        state_root: &Path,
        logs: &Path,
        pid: u32,
        resume_token: Option<String>,
    ) -> io::Result<Self> {
        smelt_view::display_layout::restore_kitty_detection(state_root);
        smelt_view::display_layout::update_kitty_geometry();
        smelt_term::output::open();
        let mut terminal = TuiTerminal::claim()?;
        let stderr = StderrLog::start(logs);
        let (input, mut replies) = TerminalInput::spawn()?;
        let answers_due = tokio::time::Instant::now() + crate::terminal_colors::LONGEST_WAIT;
        let mut write = |bytes: &[u8]| terminal.write_control_sequence(bytes).is_ok();
        let colors = ColorProbe::start(state_root.to_path_buf(), &mut replies, &mut write).await;
        // Its answer arrives while the loop runs, so no frame waits for it.
        let kitty = KittyProbe::start(&replies, write);
        Ok(Self {
            terminal,
            input,
            replies,
            kitty,
            colors,
            program_resume: resume_token.and_then(|token| ProgramResume::new(token, pid)),
            answers_due,
            _stderr: stderr,
        })
    }

    pub(crate) async fn next(&mut self) -> AttachmentEvent {
        tokio::select! {
            biased;
            // A hangup may never signal the process that belongs to the
            // terminal (SIGHUP ignored, as under nohup), but input ends.
            event = self.input.recv() => event.map_or(AttachmentEvent::Closed, AttachmentEvent::Input),
            reply = self.replies.recv(self.kitty.pending()) => AttachmentEvent::Reply(reply),
        }
    }

    /// Input that already arrived.
    pub(crate) fn try_input(&mut self) -> Option<Event> {
        self.input.try_recv().ok()
    }

    pub(crate) fn terminal(&mut self) -> &mut TuiTerminal {
        &mut self.terminal
    }

    /// Lend the terminal to `run`, away from smelt's input reader.
    pub(crate) fn suspend<R>(&mut self, run: impl FnOnce() -> io::Result<R>) -> io::Result<R> {
        let _paused = self.input.pause_handle().pause()?;
        self.terminal.suspended(run)
    }

    /// Whether the terminal's graphics support or cell size may differ from
    /// what was drawn, and images have to be sent again.
    #[cfg(unix)]
    pub(crate) fn graphics_answered(&mut self, layers: Option<u8>, viewer_joined: bool) -> bool {
        let supported = layers.is_some();
        let resend = layers.is_some_and(smelt_term::kitty::set_tmux_layers) || viewer_joined;
        smelt_view::display_layout::set_kitty_detected(supported);
        let terminal = &mut self.terminal;
        self.kitty.answered(supported, |bytes| {
            terminal.write_control_sequence(bytes).is_ok()
        });
        resend
    }

    /// A font change resizes cells without changing the grid.
    #[cfg(unix)]
    pub(crate) fn resized(&mut self) {
        smelt_view::display_layout::update_kitty_geometry();
        let terminal = &mut self.terminal;
        self.kitty.resized(&self.replies, |bytes| {
            terminal.write_control_sequence(bytes).is_ok()
        });
    }

    /// Tell the terminal the command that reopens the session, or `None` when
    /// it should not reopen it.
    pub(crate) fn sync_program_resume(&mut self, target: Option<program_resume::Target>) {
        let terminal = &mut self.terminal;
        if let Some(resume) = &mut self.program_resume {
            resume.sync(target, |bytes| {
                terminal.write_control_sequence(bytes).is_ok()
            });
        }
    }

    /// Give the terminal back. A session that leaves soon after it came lets
    /// the reader take the terminal's answers first, which would otherwise
    /// reach the shell as typed text. Returns whether the terminal took all
    /// output, and is as it was before.
    pub(crate) async fn release(mut self) -> bool {
        while self.colors.pending() || self.kitty.pending() {
            let reply = self.replies.recv(self.kitty.pending());
            match tokio::time::timeout_at(self.answers_due, reply).await {
                #[cfg(unix)]
                Ok(TerminalReply::Colors(colors)) => {
                    self.colors.answered(*colors);
                }
                #[cfg(unix)]
                Ok(TerminalReply::KittyGraphics(layers)) => {
                    self.kitty.answered(layers.is_some(), |_| false);
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
        // No thread may read on once the terminal has its modes back.
        drop(self.input);
        drop(self.terminal);
        smelt_term::output::close()
    }
}

/// The link to the window process, which outlives the use of its terminal: the
/// session still prints there when it ends.
#[cfg(unix)]
pub struct Held {
    pid: u32,
    link: Link<FromSession, FromWindow>,
    /// Handed to the process that takes over after a restart.
    stream: UnixStream,
    /// What arrived while a command ran.
    missed: VecDeque<FromWindow>,
}

#[cfg(unix)]
impl Held {
    pub(crate) fn new(pid: u32, stream: UnixStream) -> io::Result<Self> {
        Ok(Self {
            pid,
            link: Link::new(stream.try_clone()?)?,
            stream,
            missed: VecDeque::new(),
        })
    }

    pub(crate) fn pid(&self) -> u32 {
        self.pid
    }

    /// `None` once the window process is gone.
    pub(crate) async fn receive(&mut self) -> Option<FromWindow> {
        if let Some(message) = self.missed.pop_front() {
            return Some(message);
        }
        self.link.receive().await
    }

    /// A window that is gone shows as the end of its messages.
    pub(crate) fn send(&self, message: &FromSession) {
        let _ = self.link.send(message);
    }

    /// Wait for the window process to run `command`.
    pub(crate) fn run(&mut self, command: TerminalCommand) -> io::Result<Finished> {
        self.link.send(&FromSession::Run(command))?;
        tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(async {
                loop {
                    match self.link.receive().await {
                        Some(FromWindow::Ran { result }) => {
                            return result.map_err(io::Error::other);
                        }
                        Some(message) => self.missed.push_back(message),
                        None => return Err(io::ErrorKind::ConnectionReset.into()),
                    }
                }
            })
        })
    }

    /// The link and the window's process, for the process that replaces this
    /// one.
    pub fn into_parts(self) -> (UnixStream, u32) {
        (self.stream, self.pid)
    }
}

/// Keys come from the terminal, also when something is piped to smelt.
/// Returns what was on standard input instead.
#[cfg(unix)]
pub fn read_from_terminal() -> io::Result<Option<OwnedFd>> {
    use std::io::IsTerminal;
    use std::os::fd::AsFd;
    if io::stdin().is_terminal() {
        return Ok(None);
    }
    let terminal = smelt_term::open_terminal(libc::O_RDWR)?;
    let piped = io::stdin().as_fd().try_clone_to_owned()?;
    redirect(&terminal, libc::STDIN_FILENO)?;
    Ok(Some(piped))
}

/// Make `stdio` the standard streams of this process.
#[cfg(unix)]
pub(crate) fn use_stdio(stdio: &[OwnedFd; 3]) -> io::Result<()> {
    for (stream, fd) in stdio.iter().enumerate() {
        redirect(fd, stream as libc::c_int)?;
    }
    Ok(())
}

/// Keeps stray output from corrupting the display: stderr goes to the log
/// while smelt draws. Dropping it restores the terminal's.
pub(crate) struct StderrLog {
    #[cfg(unix)]
    saved: Option<std::os::fd::OwnedFd>,
}

impl StderrLog {
    pub(crate) fn start(logs: &Path) -> Self {
        #[cfg(unix)]
        {
            use std::os::fd::AsFd;
            let saved = open_log(logs).ok().and_then(|log| {
                let saved = io::stderr().as_fd().try_clone_to_owned().ok()?;
                redirect(&log, libc::STDERR_FILENO).ok()?;
                Some(saved)
            });
            Self { saved }
        }
        #[cfg(not(unix))]
        {
            let _ = logs;
            Self {}
        }
    }
}

impl Drop for StderrLog {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(saved) = self.saved.take() {
            let _ = redirect(&saved, libc::STDERR_FILENO);
        }
    }
}

/// Let go of the terminal for good: nothing reads, and what is printed goes
/// to the log.
#[cfg(unix)]
pub(crate) fn drop_stdio(logs: &Path) -> io::Result<()> {
    let null = std::fs::File::options()
        .read(true)
        .write(true)
        .open("/dev/null")?;
    redirect(&null, libc::STDIN_FILENO)?;
    redirect(&null, libc::STDOUT_FILENO)?;
    redirect(&open_log(logs)?, libc::STDERR_FILENO)
}

#[cfg(unix)]
fn open_log(logs: &Path) -> io::Result<std::fs::File> {
    std::fs::create_dir_all(logs)?;
    std::fs::File::options()
        .create(true)
        .append(true)
        .open(logs.join("stderr.log"))
}

#[cfg(unix)]
fn redirect(from: &impl std::os::fd::AsRawFd, to: libc::c_int) -> io::Result<()> {
    // SAFETY: `from` is open, and `to` is a standard stream.
    if unsafe { libc::dup2(from.as_raw_fd(), to) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
