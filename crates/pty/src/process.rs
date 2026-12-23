//! The program and its pseudo terminal.

use std::future::pending;
use std::os::unix::process::ExitStatusExt;
use std::process::ExitStatus;
use std::sync::MutexGuard;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Child;
use tokio::sync::mpsc;
use tokio::time::{sleep_until, timeout, Instant};

use crate::screen::{News, Screen};
use crate::{Command, Exit, Input, Shared, Size};

const READ_BYTES: usize = 64 * 1024;
/// How long to wait for more output once the program ended. Something it left
/// in the background can keep the terminal open for ever.
const DRAIN: Duration = Duration::from_millis(250);
/// How long a program may take to end after its terminal hung up.
const HANG_UP: Duration = Duration::from_secs(2);

/// How long to wait before the next report of what a program did, so one that
/// rings the bell for every line does not keep the host busy.
const REPORT_GAP: Duration = Duration::from_millis(50);

/// Variables that tell a program which terminal it runs in, or let it talk to
/// one: they describe the terminal smelt runs in, not this one.
const OUTER_TERMINAL: &[&str] = &[
    "ALACRITTY_LOG",
    "ALACRITTY_SOCKET",
    "ALACRITTY_WINDOW_ID",
    "COLORFGBG",
    "COLUMNS",
    "GHOSTTY_BIN_DIR",
    "GHOSTTY_RESOURCES_DIR",
    "GHOSTTY_SHELL_FEATURES",
    "HERDR_ENV",
    "HERDR_PANE_ID",
    "ITERM_PROFILE",
    "ITERM_SESSION_ID",
    "KITTY_LISTEN_ON",
    "KITTY_PID",
    "KITTY_PUBLIC_KEY",
    "KITTY_WINDOW_ID",
    "KONSOLE_DBUS_SERVICE",
    "KONSOLE_DBUS_SESSION",
    "KONSOLE_VERSION",
    "LC_TERMINAL",
    "LC_TERMINAL_VERSION",
    "LINES",
    "NVIM",
    "STY",
    "TERMCAP",
    "TERMINFO",
    "TERM_PROGRAM_VERSION",
    "TERM_SESSION_ID",
    "TMUX",
    "TMUX_PANE",
    "VTE_VERSION",
    "WEZTERM_EXECUTABLE",
    "WEZTERM_PANE",
    "WEZTERM_UNIX_SOCKET",
    "WINDOWID",
    "WT_PROFILE_ID",
    "WT_SESSION",
    "ZELLIJ",
    "ZELLIJ_PANE_ID",
    "ZELLIJ_SESSION_NAME",
];

/// Run `command` to its end. `typed` is input that came before it started.
pub(crate) async fn run(
    command: Command,
    size: Size,
    typed: Vec<u8>,
    shared: &Shared,
    mut inputs: mpsc::UnboundedReceiver<Input>,
) -> Result<Exit, String> {
    let (mut pty, mut child) = spawn(&command, size)?;
    let mut pending_write = typed;
    let mut buffer = vec![0; READ_BYTES];
    let mut open = true;
    let mut ended: Option<(ExitStatus, Instant)> = None;
    let mut news = News::default();
    let mut report_at = Instant::now();

    let status = loop {
        match ended {
            Some((status, _)) if !open => break status,
            _ => {}
        }
        let (mut reader, mut writer) = pty.split();
        let flush_at = shared.screen().flush_at().map(Instant::from);
        tokio::select! {
            read = reader.read(&mut buffer), if open => match read {
                Ok(count) if count > 0 => {
                    pending_write.extend(shared.receive(&buffer[..count], &mut news));
                }
                // Linux reports the end of a terminal as an error.
                _ => open = false,
            },
            written = writer.write(&pending_write), if open && !pending_write.is_empty() => {
                match written {
                    Ok(count) => drop(pending_write.drain(..count)),
                    Err(_) => pending_write.clear(),
                }
            }
            input = inputs.recv(), if ended.is_none() => match input {
                Some(Input::Write(bytes)) => pending_write.extend(bytes),
                Some(Input::Resize(size)) => {
                    // The program keeps its old size, which is not worth
                    // ending it for.
                    let _ = pty.resize(pty_process::Size::new(size.rows, size.columns));
                }
                Some(Input::Stop) | None => {
                    drop(pty);
                    shared.report(&mut news);
                    return hang_up(child).await;
                }
            },
            () = at(flush_at) => pending_write.extend(shared.flush(&mut news)),
            () = at((!news.is_empty()).then_some(report_at)) => {
                shared.report(&mut news);
                report_at = Instant::now() + REPORT_GAP;
            }
            status = child.wait(), if ended.is_none() => {
                let status = status.map_err(|error| error.to_string())?;
                ended = Some((status, Instant::now() + DRAIN));
            }
            () = at(ended.map(|(_, drained)| drained)) => open = false,
        }
    };
    shared.flush(&mut news);
    shared.report(&mut news);
    Ok(exit(status))
}

async fn at(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => sleep_until(deadline).await,
        None => pending().await,
    }
}

fn spawn(command: &Command, size: Size) -> Result<(pty_process::Pty, Child), String> {
    if let Some(cwd) = command.cwd.as_ref().filter(|cwd| !cwd.is_dir()) {
        return Err(format!("no such directory: {}", cwd.display()));
    }
    let (pty, pts) = pty_process::open().map_err(|error| error.to_string())?;
    pty.resize(pty_process::Size::new(size.rows, size.columns))
        .map_err(|error| error.to_string())?;
    let mut process = pty_process::Command::new(&command.program).args(&command.args);
    for name in OUTER_TERMINAL {
        process = process.env_remove(name);
    }
    process = process
        .env("TERM", "xterm-256color")
        .env("COLORTERM", "truecolor")
        .env("TERM_PROGRAM", "smelt")
        .envs(command.env.iter().map(|(name, value)| (name, value)));
    if let Some(cwd) = &command.cwd {
        process = process.current_dir(cwd).env("PWD", cwd);
    }
    let child = process
        .spawn(pts)
        .map_err(|error| format!("{}: {error}", command.program))?;
    Ok((pty, child))
}

/// Wait for a program whose terminal is gone, which gets it a `SIGHUP`.
async fn hang_up(mut child: Child) -> Result<Exit, String> {
    let status = match timeout(HANG_UP, child.wait()).await {
        Ok(status) => status,
        Err(_) => {
            if let Some(group) = child.id().and_then(|id| i32::try_from(id).ok()) {
                // SAFETY: `kill` takes no pointers. The child is not reaped
                // yet, so its process group still belongs to it.
                unsafe { libc::kill(-group, libc::SIGKILL) };
            }
            child.wait().await
        }
    };
    status.map(exit).map_err(|error| error.to_string())
}

fn exit(status: ExitStatus) -> Exit {
    match (status.code(), status.signal()) {
        (Some(code), _) => Exit::Code(code),
        (None, Some(signal)) => Exit::Signal(signal),
        (None, None) => Exit::Failed(status.to_string()),
    }
}

impl Shared {
    /// Show output of the program. Returns the replies to it.
    fn receive(&self, bytes: &[u8], news: &mut News) -> Vec<u8> {
        let mut screen = self.screen();
        screen.receive(bytes);
        self.settle(screen, news)
    }

    /// Show output held back by a synchronized update.
    fn flush(&self, news: &mut News) -> Vec<u8> {
        let mut screen = self.screen();
        screen.flush();
        self.settle(screen, news)
    }

    fn settle(&self, mut screen: MutexGuard<'_, Screen>, news: &mut News) -> Vec<u8> {
        let changed = screen.flush_at().is_none();
        let replies = screen.take_events(news);
        drop(screen);
        if changed {
            self.mark_changed();
        }
        replies
    }

    fn report(&self, news: &mut News) {
        news.take().for_each(|event| (self.events)(event));
    }
}
