//! The process that the terminal runs. It holds the window for a session,
//! which runs in a process of its own without belonging to any terminal, so
//! it can leave this window and go on, or come to another one.

use smelt_control::window::{FromSession, FromWindow, Link, Window};
use smelt_term::SavedTerminal;
use std::ffi::OsString;
use std::io::{self, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Command, ExitStatus};
use std::time::{Duration, Instant};
use tokio::process::Child;
use tokio::signal::unix::{signal, SignalKind};

/// What a shell reports for a process that a signal ended, less the signal.
const SIGNALLED: i32 = 128;

/// How long a session may take to save its work once its window closes.
/// Terminals and shells repeat the signals that say so.
const CLOSING_PATIENCE: Duration = Duration::from_secs(2);

/// The terminal that this process runs in.
pub struct Terminal {
    saved: SavedTerminal,
    /// What was piped to smelt, for the session to read.
    piped: Option<OwnedFd>,
}

impl Terminal {
    /// `None` if there is none that a session can use.
    pub fn take() -> Option<Self> {
        let piped = tui::window::read_from_terminal().ok()?;
        match SavedTerminal::save() {
            Ok(saved) => Some(Self { saved, piped }),
            Err(_) => {
                if let Some(piped) = piped {
                    // SAFETY: both descriptors are open.
                    unsafe { libc::dup2(piped.as_raw_fd(), libc::STDIN_FILENO) };
                }
                None
            }
        }
    }
}

/// Show in `terminal` the session that this process's command line asks for,
/// and whichever takes its place. Returns the exit status.
pub fn hold(exe: &Path, terminal: Terminal) -> i32 {
    match show_sessions(exe, terminal) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("error: {error}");
            1
        }
    }
}

fn show_sessions(exe: &Path, terminal: Terminal) -> io::Result<i32> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let code = runtime.block_on(async {
        let mut signals = Signals::new()?;
        let args = std::env::args_os().skip(1).collect();
        let mut shown = Shown::start(exe, args, terminal.piped)?;
        loop {
            let end = shown.follow(&mut signals).await;
            shown.restore(&terminal.saved);
            match end {
                End::Exit(code) => return Ok(code),
                End::Lost => return shown.exit_status().await,
                End::Detached { reason } => {
                    // The terminal may be gone.
                    let _ = io::stdout().write_all(reason.as_bytes());
                    return Ok(0);
                }
                End::Switch { session, args } => {
                    shown = match Shown::attach(&session).await? {
                        Some(shown) => shown,
                        None => {
                            let mut args: Vec<OsString> =
                                args.into_iter().map(Into::into).collect();
                            args.extend(["--resume".into(), session.into()]);
                            Shown::start(exe, args, None)?
                        }
                    };
                }
            }
        }
    });
    // A command that still reads the terminal must not hold up the exit.
    runtime.shutdown_background();
    code
}

struct Signals {
    resized: tokio::signal::unix::Signal,
    interrupt: tokio::signal::unix::Signal,
    quit: tokio::signal::unix::Signal,
    terminate: tokio::signal::unix::Signal,
    hangup: tokio::signal::unix::Signal,
}

enum Signal {
    Resized,
    /// Ctrl-C or Ctrl-\, meant for whatever runs in the terminal.
    Key(SignalKind),
    Close(SignalKind),
}

/// What the session hears of a signal that ends programs.
fn ending(kind: SignalKind) -> FromWindow {
    if kind == SignalKind::hangup() {
        FromWindow::Closed
    } else {
        FromWindow::Terminate
    }
}

impl Signals {
    fn new() -> io::Result<Self> {
        Ok(Self {
            resized: signal(SignalKind::window_change())?,
            interrupt: signal(SignalKind::interrupt())?,
            quit: signal(SignalKind::quit())?,
            terminate: signal(SignalKind::terminate())?,
            hangup: signal(SignalKind::hangup())?,
        })
    }

    async fn next(&mut self) -> Signal {
        tokio::select! {
            _ = self.resized.recv() => Signal::Resized,
            _ = self.interrupt.recv() => Signal::Key(SignalKind::interrupt()),
            _ = self.quit.recv() => Signal::Key(SignalKind::quit()),
            _ = self.terminate.recv() => Signal::Close(SignalKind::terminate()),
            _ = self.hangup.recv() => Signal::Close(SignalKind::hangup()),
        }
    }
}

/// How the session left the window.
enum End {
    Exit(i32),
    /// It is gone without a word.
    Lost,
    Detached {
        reason: String,
    },
    Switch {
        session: String,
        args: Vec<String>,
    },
}

/// What a session did with the terminal's modes.
enum Modes {
    /// It never said that it takes the terminal, but may have asked something
    /// there.
    Untouched,
    Taken,
    Restored,
}

/// The session in the window.
struct Shown {
    link: Link<FromWindow, FromSession>,
    /// Its process, if this one started it.
    child: Option<Child>,
    modes: Modes,
}

impl Shown {
    fn start(exe: &Path, args: Vec<OsString>, input: Option<OwnedFd>) -> io::Result<Self> {
        let (link, theirs) = UnixStream::pair()?;
        let mut command = Command::new(exe);
        command.args(args);
        if let Some(input) = input {
            command.stdin(input);
        }
        if let Some(name) = std::env::args_os().next() {
            use std::os::unix::process::CommandExt;
            command.arg0(name);
        }
        Window::pass(&mut command, &theirs, std::process::id());
        smelt_control::detach(&mut command);
        let child = tokio::process::Command::from(command)
            .spawn()
            .map_err(|error| {
                io::Error::other(format!("cannot start {}: {error}", exe.display()))
            })?;
        Ok(Self {
            link: Link::new(link)?,
            child: Some(child),
            modes: Modes::Untouched,
        })
    }

    /// `None` if the session does not run.
    async fn attach(session: &str) -> io::Result<Option<Self>> {
        // Names and values that are not UTF-8 say nothing about a terminal.
        let env = std::env::vars_os()
            .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
            .collect();
        let link = smelt_control::attach(session, env)
            .await
            .map_err(|error| io::Error::other(error.to_string()))?;
        link.map(|link| {
            Ok(Self {
                link: Link::new(link)?,
                child: None,
                modes: Modes::Untouched,
            })
        })
        .transpose()
    }

    /// Serve the session until it leaves the window.
    async fn follow(&mut self, signals: &mut Signals) -> End {
        let mut closing: Option<(Instant, SignalKind)> = None;
        loop {
            tokio::select! {
                signal = signals.next() => match signal {
                    Signal::Resized => self.tell(FromWindow::Resized),
                    Signal::Key(kind) | Signal::Close(kind) => {
                        // A session that does not answer cannot save anything.
                        let stuck = closing.is_some_and(|(since, _)| since.elapsed() > CLOSING_PATIENCE);
                        if stuck || matches!(self.modes, Modes::Untouched) {
                            self.kill();
                            return End::Exit(signalled(kind));
                        }
                        if closing.is_none() {
                            closing = Some((Instant::now(), kind));
                            self.tell(ending(kind));
                        }
                    }
                },
                message = self.link.receive() => match message {
                    Some(FromSession::Ready) => {
                        self.modes = Modes::Taken;
                        // A session that restarted meanwhile missed it.
                        if let Some((_, kind)) = closing {
                            self.tell(ending(kind));
                        }
                    }
                    Some(FromSession::Released) => self.modes = Modes::Restored,
                    Some(FromSession::Moved { cwd }) => {
                        // A directory that is gone by now is not worth a word
                        // on a screen that belongs to the session.
                        let _ = std::env::set_current_dir(cwd);
                    }
                    Some(FromSession::Run(command)) => {
                        let result = run(command, &self.link, signals).await;
                        self.tell(FromWindow::Ran { result });
                    }
                    Some(FromSession::Detached { reason }) => return End::Detached { reason },
                    Some(FromSession::Switch { session, args }) => {
                        return match closing {
                            Some((_, kind)) => End::Exit(signalled(kind)),
                            None => End::Switch { session, args },
                        };
                    }
                    Some(FromSession::Ended { code }) => return End::Exit(code),
                    None => return End::Lost,
                },
            }
        }
    }

    fn tell(&self, message: FromWindow) {
        // A session that is gone ends its messages, which the loop sees.
        let _ = self.link.send(&message);
    }

    /// Undo what the session left behind on the terminal.
    fn restore(&self, terminal: &SavedTerminal) {
        let _ = match self.modes {
            Modes::Untouched => terminal.leave_raw_mode(),
            Modes::Taken => terminal.restore(),
            Modes::Restored => Ok(()),
        };
    }

    /// The status of a session that ended without a word.
    async fn exit_status(self) -> io::Result<i32> {
        let Some(mut child) = self.child else {
            eprintln!("error: the session ended unexpectedly");
            return Ok(1);
        };
        Ok(status_code(child.wait().await?))
    }

    /// End a session that this window started, with everything it runs.
    fn kill(&self) {
        if let Some(pid) = self.child.as_ref().and_then(Child::id) {
            // SAFETY: the process is not reaped, so its ID still names the
            // group that it leads.
            unsafe { libc::kill(-(pid as libc::pid_t), libc::SIGKILL) };
        }
    }
}

/// Run `command` in the terminal, which gets the keys that send signals.
async fn run(
    command: smelt_control::terminal_command::TerminalCommand,
    link: &Link<FromWindow, FromSession>,
    signals: &mut Signals,
) -> Result<smelt_control::terminal_command::Finished, String> {
    let mut running = tokio::task::spawn_blocking(move || command.run());
    loop {
        tokio::select! {
            finished = &mut running => {
                return finished
                    .map_err(|error| error.to_string())?
                    .map_err(|error| error.to_string());
            }
            signal = signals.next() => {
                let message = match signal {
                    Signal::Resized => FromWindow::Resized,
                    Signal::Key(_) => continue,
                    Signal::Close(kind) => ending(kind),
                };
                let _ = link.send(&message);
            }
        }
    }
}

fn signalled(kind: SignalKind) -> i32 {
    SIGNALLED + kind.as_raw_value()
}

fn status_code(status: ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    status
        .code()
        .or_else(|| status.signal().map(|signal| SIGNALLED + signal))
        .unwrap_or(1)
}
