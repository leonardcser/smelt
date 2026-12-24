//! Terminal input reader with explicit escape-sequence disambiguation.
//!
//! Crossterm's `EventStream` parser may emit a bare `Esc` when the OS hands it
//! only the first byte of a longer terminal sequence. Mouse reports are ESC-led
//! (`CSI < ... M`), so that split can leave the remaining bytes to be routed as
//! printable prompt input. This reader owns stdin byte parsing and waits briefly
//! before deciding that a lone ESC is a real key.

use std::io;
#[cfg(unix)]
use std::time::Duration;

use crossterm::event::Event;
#[cfg(any(unix, test))]
use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use smelt_term::TerminalColors;

#[cfg(unix)]
const ESC_TIMEOUT: Duration = Duration::from_millis(40);
#[cfg(unix)]
const KITTY_PROBE: &[u8] = b"\x1b_Gi=16777214,a=q,t=d,f=24,s=1,v=1;AAAA\x1b\\";
#[cfg(unix)]
/// The cell size in pixels, then a status report. Only the second is answered
/// everywhere, which ends the wait.
const CELL_PIXEL_QUERY: &[u8] = b"\x1b[16t\x1b[5n";
/// Primary device attributes request. Terminals answer queries in order, so a
/// reply to this one arriving before the kitty reply proves the terminal does
/// not implement the kitty graphics protocol.
#[cfg(unix)]
const DEVICE_ATTRIBUTES_QUERY: &[u8] = b"\x1b[c";

pub(crate) struct TerminalInput {
    rx: tokio::sync::mpsc::UnboundedReceiver<Event>,
    shutdown: Option<platform::Shutdown>,
}

#[derive(Clone)]
pub(crate) struct TerminalInputPause {
    control: platform::Control,
}

pub(crate) struct PausedTerminalInput {
    control: platform::Control,
}

impl TerminalInputPause {
    pub(crate) fn pause(&self) -> io::Result<PausedTerminalInput> {
        let (ack_tx, ack_rx) = std::sync::mpsc::channel();
        self.control.send(ReaderCommand::Pause(ack_tx))?;
        ack_rx.recv().map_err(|_| {
            io::Error::new(io::ErrorKind::BrokenPipe, "terminal input reader stopped")
        })?;
        Ok(PausedTerminalInput {
            control: self.control.clone(),
        })
    }
}

impl Drop for PausedTerminalInput {
    fn drop(&mut self) {
        let _ = self.control.send(ReaderCommand::Resume);
    }
}

enum ReaderCommand {
    Pause(std::sync::mpsc::Sender<()>),
    Resume,
    Shutdown,
}

// Acknowledging a pause must happen on the reader thread, between reads.
fn handle_reader_command(
    mut command: ReaderCommand,
    commands: &std::sync::mpsc::Receiver<ReaderCommand>,
) -> bool {
    let mut pauses = 0usize;
    loop {
        match command {
            ReaderCommand::Pause(ack) => {
                if ack.send(()).is_ok() {
                    pauses += 1;
                }
            }
            ReaderCommand::Resume => pauses = pauses.saturating_sub(1),
            ReaderCommand::Shutdown => return false,
        }
        if pauses == 0 {
            return true;
        }
        command = match commands.recv() {
            Ok(command) => command,
            Err(_) => return false,
        };
    }
}

/// Answers to smelt's own terminal queries, kept apart from [`TerminalInput`]
/// so the event loop can wait on input and replies at the same time.
pub(crate) struct TerminalReplies {
    #[cfg(unix)]
    refresh: tokio::sync::mpsc::Sender<()>,
    #[cfg(unix)]
    tmux_rx: tokio::sync::mpsc::Receiver<TerminalReply>,
    #[cfg(unix)]
    direct_rx: tokio::sync::mpsc::UnboundedReceiver<TerminalReply>,
}

#[cfg_attr(not(unix), allow(dead_code))]
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum TerminalReply {
    /// When the terminal implements the kitty graphics protocol, how many
    /// tmux servers graphics pass through to reach it.
    KittyGraphics(Option<u8>),
    TmuxGraphics {
        layers: Option<u8>,
        attached: bool,
    },
    /// Cell width and height in pixels.
    CellPixels((u32, u32)),
    /// The colors reported before a status report, which ends the answer to
    /// a color query.
    Colors(Box<TerminalColors>),
}

impl TerminalInput {
    /// Start reading terminal input.
    pub(crate) fn spawn() -> io::Result<(Self, TerminalReplies)> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        #[cfg(unix)]
        let (direct_tx, direct_rx) = tokio::sync::mpsc::unbounded_channel();
        #[cfg(unix)]
        let shutdown = platform::spawn_reader(tx, direct_tx)?;
        #[cfg(not(unix))]
        let shutdown = platform::spawn_reader(tx)?;
        let input = Self {
            rx,
            shutdown: Some(shutdown),
        };
        #[cfg(unix)]
        let (refresh, requests) = tokio::sync::mpsc::channel(1);
        #[cfg(unix)]
        let (answers, tmux_rx) = tokio::sync::mpsc::channel(1);
        #[cfg(unix)]
        if let Ok(pane) = std::env::var("TMUX_PANE") {
            tokio::spawn(watch_tmux(pane, requests, answers));
        }
        let replies = TerminalReplies {
            #[cfg(unix)]
            refresh,
            #[cfg(unix)]
            tmux_rx,
            #[cfg(unix)]
            direct_rx,
        };
        Ok((input, replies))
    }

    #[cfg(all(unix, test))]
    fn spawn_from_fd(fd: std::os::fd::RawFd) -> io::Result<(Self, TerminalReplies)> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let (direct_tx, replies) = TerminalReplies::for_test();
        let shutdown = platform::spawn_reader_from_fd(fd, tx, direct_tx)?;
        let input = Self {
            rx,
            shutdown: Some(shutdown),
        };
        Ok((input, replies))
    }

    pub(crate) fn pause_handle(&self) -> TerminalInputPause {
        TerminalInputPause {
            control: self
                .shutdown
                .as_ref()
                .expect("active terminal input")
                .control
                .clone(),
        }
    }

    pub(crate) async fn recv(&mut self) -> Option<Event> {
        self.rx.recv().await
    }

    pub(crate) fn try_recv(&mut self) -> Result<Event, tokio::sync::mpsc::error::TryRecvError> {
        self.rx.try_recv()
    }
}

impl Drop for TerminalInput {
    fn drop(&mut self) {
        drop(self.shutdown.take());
    }
}

impl TerminalReplies {
    /// Replies that come from the returned sender.
    #[cfg(all(unix, test))]
    pub(crate) fn for_test() -> (tokio::sync::mpsc::UnboundedSender<TerminalReply>, Self) {
        let (direct_tx, direct_rx) = tokio::sync::mpsc::unbounded_channel();
        let replies = Self {
            refresh: tokio::sync::mpsc::channel(1).0,
            tmux_rx: tokio::sync::mpsc::channel(1).1,
            direct_rx,
        };
        (direct_tx, replies)
    }

    /// Coalesce requests during a resize. A tmux reply can also arrive when
    /// another terminal attaches without changing the pane size.
    #[cfg(unix)]
    fn detect_tmux_client(&self) {
        let _ = self.refresh.try_send(());
    }

    /// Drops a direct graphics answer unless its query is outstanding.
    pub(crate) async fn recv(&mut self, kitty_probe_pending: bool) -> TerminalReply {
        #[cfg(unix)]
        loop {
            let reply = tokio::select! {
                Some(reply) = self.tmux_rx.recv() => reply,
                Some(reply) = self.direct_rx.recv() => reply,
                else => std::future::pending().await,
            };
            if kitty_probe_pending || !matches!(reply, TerminalReply::KittyGraphics(_)) {
                return reply;
            }
        }
        #[cfg(not(unix))]
        {
            let _ = kitty_probe_pending;
            std::future::pending().await
        }
    }
}

/// Kitty graphics detection. Outside tmux smelt asks the terminal directly.
/// tmux drops the terminal's answer, so there smelt asks tmux which terminal
/// the client runs in, and tmux answers the cell-size query itself. Answers
/// arrive from [`TerminalReplies::recv`] while the event loop runs.
pub(crate) struct KittyProbe {
    #[cfg(unix)]
    in_tmux: bool,
    pending: bool,
    #[cfg(unix)]
    supported: bool,
    /// Cell size queries that were not answered yet.
    measuring: u32,
}

impl KittyProbe {
    /// Sends the first query. `write` sends a control sequence and reports
    /// whether it reached a terminal.
    pub(crate) fn start(replies: &TerminalReplies, mut write: impl FnMut(&[u8]) -> bool) -> Self {
        #[cfg(unix)]
        {
            let in_tmux = std::env::var_os("TMUX").is_some();
            let mut probe = Self {
                in_tmux,
                pending: false,
                supported: false,
                measuring: 0,
            };
            if in_tmux {
                replies.detect_tmux_client();
                probe.measure(write);
            } else {
                probe.pending = write(&kitty_probe_query());
            }
            probe
        }
        #[cfg(not(unix))]
        {
            let _ = (replies, &mut write);
            Self {
                pending: false,
                measuring: 0,
            }
        }
    }

    /// Whether an answer is still awaited; pass to [`TerminalReplies::recv`].
    pub(crate) fn pending(&self) -> bool {
        self.pending
    }

    #[cfg(unix)]
    fn measure(&mut self, mut write: impl FnMut(&[u8]) -> bool) {
        self.measuring += u32::from(write(CELL_PIXEL_QUERY));
    }

    /// Whether the answer to a cell size query is still awaited.
    pub(crate) fn measuring(&self) -> bool {
        self.measuring > 0
    }

    /// The status report behind a cell size arrived.
    #[cfg(unix)]
    pub(crate) fn measured(&mut self) {
        self.measuring = self.measuring.saturating_sub(1);
    }

    /// Records a [`TerminalReply::KittyGraphics`] answer.
    #[cfg(unix)]
    pub(crate) fn answered(&mut self, supported: bool, write: impl FnMut(&[u8]) -> bool) {
        self.pending = false;
        self.supported = supported;
        if supported && !self.in_tmux {
            self.measure(write);
        }
    }

    /// A font change can alter cell pixels without changing rows or columns.
    /// Inside tmux a resize can also mean another client took over the window,
    /// so ask tmux again, at most once at a time while resize events stream in.
    #[cfg(unix)]
    pub(crate) fn resized(&mut self, replies: &TerminalReplies, write: impl FnMut(&[u8]) -> bool) {
        if self.in_tmux {
            replies.detect_tmux_client();
        }
        if self.in_tmux || self.supported {
            self.measure(write);
        }
    }
}

/// The kitty graphics query, followed by the device attributes fence. Only
/// for a terminal reached directly: tmux forwards the query to the outer
/// terminal but drops its answer, so use [`tmux_client_supports_kitty`] there.
#[cfg(unix)]
fn kitty_probe_query() -> Vec<u8> {
    let mut query = KITTY_PROBE.to_vec();
    query.extend_from_slice(DEVICE_ATTRIBUTES_QUERY);
    query
}

/// A second viewer can attach without changing either focus or pane size.
/// tmux replays placeholder cells, but not graphics passthrough. Track client
/// lifetimes, not activity timestamps (which change on every keystroke).
#[cfg(unix)]
async fn watch_tmux(
    pane: String,
    mut refresh: tokio::sync::mpsc::Receiver<()>,
    replies: tokio::sync::mpsc::Sender<TerminalReply>,
) {
    let mut viewers = Vec::new();
    loop {
        let requested = tokio::select! {
            request = refresh.recv() => match request { Some(()) => true, None => return },
            _ = tokio::time::sleep(std::time::Duration::from_secs(2)) => false,
        };
        if !requested && !smelt_term::kitty::has_live_images() {
            continue;
        }
        let Some(listing) = tmux_output(&tmux_clients_query(&pane)).await else {
            continue;
        };
        let attached = update_viewers(&mut viewers, &listing);
        if requested || attached {
            let layers = tmux_client_supports_kitty(&pane, &listing).await;
            if replies
                .send(TerminalReply::TmuxGraphics { layers, attached })
                .await
                .is_err()
            {
                return;
            }
        }
    }
}

#[cfg(unix)]
fn update_viewers(viewers: &mut Vec<String>, listing: &str) -> bool {
    let current: Vec<_> = listing
        .lines()
        .filter_map(|line| line.strip_prefix("0\t")?.rsplit('\t').next())
        .map(str::to_owned)
        .collect();
    let added = current.iter().any(|client| !viewers.contains(client));
    *viewers = current;
    added
}

/// tmux commands that print the pane's passthrough mode, then each client of
/// its session: whether it is a control-mode client, when it was last
/// active, its terminal, and whether it is an agent-mux portal.
#[cfg(unix)]
fn tmux_clients_query(pane: &str) -> [&str; 11] {
    [
        "display-message",
        "-p",
        "-t",
        pane,
        "#{allow-passthrough}",
        ";",
        "list-clients",
        "-t",
        pane,
        "-F",
        // A portal keeps its inner client alive when a new outer terminal attaches.
        "#{client_control_mode}\t#{client_activity}\t#{client_termname}\t#{client_termtype}\t#{==:#{client_pid},#{@agent-mux-portal-client}}\t#{client_pid}:#{client_created}:#{@agent-mux-viewer}",
    ]
}

/// Inside tmux, asks tmux whether the terminal that shows this pane
/// implements the kitty graphics protocol and passthrough lets graphics
/// reach it, and how many tmux servers graphics pass through. A client that
/// is itself a pane of another tmux, as when tmux is reached over SSH from a
/// tmux pane, shows the terminal past that tmux only through the session's
/// `TERM_PROGRAM`, which whoever attaches it can set.
#[cfg(unix)]
async fn tmux_client_supports_kitty(pane: &str, listing: &str) -> Option<u8> {
    let client = tmux_viewing_client(listing)?;
    let outer = if client.is_tmux() {
        tmux_output(&["show-environment", "-t", pane, "TERM_PROGRAM"]).await
    } else {
        None
    };
    tmux_kitty_layers(&client, outer.as_deref())
}

/// The tmux client that most likely shows the pane.
#[cfg(unix)]
#[derive(Debug, PartialEq, Eq)]
struct TmuxClient<'a> {
    termname: &'a str,
    termtype: &'a str,
    /// The pane's `allow-passthrough`.
    passthrough: &'a str,
    /// agent-mux marks the client of its portal, which is another machine's
    /// tmux. tmux learns `termtype` from a single query at attach and keeps
    /// it empty when the answer comes late, as on a slow link.
    portal: bool,
}

#[cfg(unix)]
impl TmuxClient<'_> {
    fn is_tmux(&self) -> bool {
        self.portal || self.termtype.starts_with("tmux ")
    }
}

/// Ignore control clients even when they advertise a terminal name. If several
/// terminals share the session, recent activity is our best guess at the viewer.
#[cfg(unix)]
fn tmux_viewing_client(listing: &str) -> Option<TmuxClient<'_>> {
    let mut lines = listing.lines();
    let passthrough = lines.next()?;
    lines
        .filter_map(|line| {
            let mut fields = line.split('\t');
            let control = fields.next()?;
            let activity: u64 = fields.next()?.parse().ok()?;
            let client = TmuxClient {
                termname: fields.next().unwrap_or_default(),
                termtype: fields.next().unwrap_or_default(),
                passthrough,
                portal: fields.next() == Some("1"),
            };
            (control == "0").then_some((activity, client))
        })
        .max_by_key(|(activity, _)| *activity)
        .map(|(_, client)| client)
}

#[cfg(unix)]
async fn tmux_output(args: &[&str]) -> Option<String> {
    let output = tokio::process::Command::new("tmux")
        .args(args)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

/// `outer` is the session's `TERM_PROGRAM` as `show-environment` prints it.
/// Matches terminals that implement kitty graphics with Unicode placeholders,
/// which is how images survive tmux redraws.
#[cfg(unix)]
fn tmux_kitty_layers(client: &TmuxClient<'_>, outer: Option<&str>) -> Option<u8> {
    if !matches!(client.passthrough, "on" | "all") {
        return None;
    }
    if [client.termname, client.termtype]
        .into_iter()
        .any(names_kitty_terminal)
    {
        return Some(1);
    }
    let outer = outer?.trim_end().strip_prefix("TERM_PROGRAM=")?;
    (client.is_tmux() && names_kitty_terminal(outer)).then_some(2)
}

#[cfg(unix)]
fn names_kitty_terminal(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.contains("kitty") || name.contains("ghostty")
}

#[cfg(unix)]
mod platform {
    use super::*;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::sync::Arc;
    use std::thread::JoinHandle;

    #[derive(Clone)]
    pub(super) struct Control(Arc<ControlInner>);

    struct ControlInner {
        commands: std::sync::mpsc::Sender<ReaderCommand>,
        write_fd: OwnedFd,
    }

    impl Control {
        pub(super) fn send(&self, command: ReaderCommand) -> io::Result<()> {
            self.0.commands.send(command).map_err(|_| {
                io::Error::new(io::ErrorKind::BrokenPipe, "terminal input reader stopped")
            })?;
            loop {
                let result =
                    unsafe { libc::write(self.0.write_fd.as_raw_fd(), [0u8].as_ptr().cast(), 1) };
                if result == 1 {
                    return Ok(());
                }
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
        }
    }

    pub(super) struct Shutdown {
        pub(super) control: Control,
        #[cfg(test)]
        read_fd: RawFd,
        thread: Option<JoinHandle<()>>,
    }

    #[cfg(test)]
    impl Shutdown {
        pub(super) fn pipe_fds(&self) -> (RawFd, RawFd) {
            (self.read_fd, self.control.0.write_fd.as_raw_fd())
        }
    }

    impl Drop for Shutdown {
        fn drop(&mut self) {
            let _ = self.control.send(ReaderCommand::Shutdown);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    pub(super) fn spawn_reader(
        tx: tokio::sync::mpsc::UnboundedSender<Event>,
        replies: tokio::sync::mpsc::UnboundedSender<TerminalReply>,
    ) -> io::Result<Shutdown> {
        spawn_reader_from_fd(open_input_fd()?, tx, replies)
    }

    pub(super) fn spawn_reader_from_fd(
        fd: RawFd,
        tx: tokio::sync::mpsc::UnboundedSender<Event>,
        replies: tokio::sync::mpsc::UnboundedSender<TerminalReply>,
    ) -> io::Result<Shutdown> {
        let (shutdown_read_fd, shutdown_write_fd) = match open_shutdown_pipe() {
            Ok(pipe) => pipe,
            Err(e) => {
                unsafe { libc::close(fd) };
                return Err(e);
            }
        };
        let (commands, command_rx) = std::sync::mpsc::channel();
        let control = Control(Arc::new(ControlInner {
            commands,
            write_fd: unsafe { OwnedFd::from_raw_fd(shutdown_write_fd) },
        }));
        let thread = match std::thread::Builder::new()
            .name("smelt-terminal-input".into())
            .spawn(move || reader_loop(fd, shutdown_read_fd, command_rx, tx, replies))
        {
            Ok(thread) => thread,
            Err(e) => {
                unsafe {
                    libc::close(fd);
                    libc::close(shutdown_read_fd);
                }
                return Err(io::Error::other(e));
            }
        };
        Ok(Shutdown {
            control,
            #[cfg(test)]
            read_fd: shutdown_read_fd,
            thread: Some(thread),
        })
    }

    fn open_input_fd() -> io::Result<RawFd> {
        unsafe {
            if libc::isatty(libc::STDIN_FILENO) == 1 {
                let fd = libc::fcntl(libc::STDIN_FILENO, libc::F_DUPFD_CLOEXEC, 0);
                if fd < 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(fd)
                }
            } else {
                let path = std::ffi::CString::new("/dev/tty").expect("literal has no nul");
                let fd = libc::open(path.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC);
                if fd < 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(fd)
                }
            }
        }
    }

    fn open_shutdown_pipe() -> io::Result<(RawFd, RawFd)> {
        let mut fds = [0; 2];
        let result = unsafe { libc::pipe(fds.as_mut_ptr()) };
        if result < 0 {
            return Err(io::Error::last_os_error());
        }
        if let Err(e) = set_cloexec(fds[0]).and_then(|_| set_cloexec(fds[1])) {
            unsafe {
                libc::close(fds[0]);
                libc::close(fds[1]);
            }
            Err(e)
        } else {
            Ok((fds[0], fds[1]))
        }
    }

    fn set_cloexec(fd: RawFd) -> io::Result<()> {
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if flags < 0 {
            return Err(io::Error::last_os_error());
        }
        let result = unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) };
        if result < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    fn reader_loop(
        fd: RawFd,
        shutdown_fd: RawFd,
        commands: std::sync::mpsc::Receiver<ReaderCommand>,
        tx: tokio::sync::mpsc::UnboundedSender<Event>,
        replies: tokio::sync::mpsc::UnboundedSender<TerminalReply>,
    ) {
        let mut parser = Parser::new();
        let mut buf = [0u8; 1024];
        loop {
            let timeout_ms = if parser.awaiting_escape_tail() {
                ESC_TIMEOUT.as_millis() as libc::c_int
            } else {
                -1
            };
            let mut pfds = [
                libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: shutdown_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let ready =
                unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms) };
            if ready < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            if ready == 0 {
                for ev in parser.flush_escape_timeout() {
                    if tx.send(ev).is_err() {
                        close_reader_fds(fd, shutdown_fd);
                        return;
                    }
                }
                continue;
            }
            if pfds[1].revents & libc::POLLIN != 0 {
                let mut wake = 0u8;
                let read = loop {
                    let read = unsafe { libc::read(shutdown_fd, (&mut wake as *mut u8).cast(), 1) };
                    if read < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    break read;
                };
                if read != 1 {
                    break;
                }
                match commands.try_recv() {
                    Ok(command) => {
                        parser = Parser::new();
                        if !handle_reader_command(command, &commands) {
                            break;
                        }
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => {}
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => break,
                }
                continue;
            }
            if pfds[1].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                break;
            }
            let input_events = pfds[0].revents;
            if input_events & (libc::POLLERR | libc::POLLNVAL) != 0 {
                break;
            }
            if input_events & (libc::POLLIN | libc::POLLHUP) == 0 {
                continue;
            }
            let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted
                    || err.kind() == io::ErrorKind::WouldBlock
                {
                    continue;
                }
                break;
            }
            if n == 0 {
                break;
            }
            if !forward(&mut parser, &buf[..n as usize], &tx, &replies) {
                close_reader_fds(fd, shutdown_fd);
                return;
            }
        }
        close_reader_fds(fd, shutdown_fd);
    }

    /// Parse `bytes` and send the results. Returns `false` once the event
    /// receiver is gone.
    fn forward(
        parser: &mut Parser,
        bytes: &[u8],
        tx: &tokio::sync::mpsc::UnboundedSender<Event>,
        replies: &tokio::sync::mpsc::UnboundedSender<TerminalReply>,
    ) -> bool {
        let events = parser.advance(bytes);
        for reply in parser.replies.drain(..) {
            let _ = replies.send(reply);
        }
        events.into_iter().all(|ev| tx.send(ev).is_ok())
    }

    fn close_reader_fds(fd: RawFd, shutdown_fd: RawFd) {
        unsafe {
            libc::close(fd);
            libc::close(shutdown_fd);
        }
    }
}

#[cfg(not(unix))]
mod platform {
    use super::*;
    #[derive(Clone)]
    pub(super) struct Control(std::sync::mpsc::Sender<ReaderCommand>);

    impl Control {
        pub(super) fn send(&self, command: ReaderCommand) -> io::Result<()> {
            self.0.send(command).map_err(|_| {
                io::Error::new(io::ErrorKind::BrokenPipe, "terminal input reader stopped")
            })
        }
    }

    pub(super) struct Shutdown {
        pub(super) control: Control,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl Drop for Shutdown {
        fn drop(&mut self) {
            let _ = self.control.send(ReaderCommand::Shutdown);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    pub(super) fn spawn_reader(
        tx: tokio::sync::mpsc::UnboundedSender<Event>,
    ) -> io::Result<Shutdown> {
        let (commands, command_rx) = std::sync::mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("smelt-terminal-input".into())
            .spawn(move || loop {
                match command_rx.try_recv() {
                    Ok(command) => {
                        if !handle_reader_command(command, &command_rx) {
                            break;
                        }
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => {}
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => break,
                }
                match crossterm::event::poll(std::time::Duration::from_millis(10)) {
                    Ok(true) => match crossterm::event::read() {
                        Ok(event) => {
                            if tx.send(event).is_err() {
                                break;
                            }
                        }
                        Err(_) => break,
                    },
                    Ok(false) => {}
                    Err(_) => break,
                }
            })
            .map_err(io::Error::other)?;
        Ok(Shutdown {
            control: Control(commands),
            thread: Some(thread),
        })
    }
}

#[cfg(any(unix, test))]
const PASTE_START: &[u8] = b"\x1b[200~";
#[cfg(any(unix, test))]
const PASTE_END: &[u8] = b"\x1b[201~";
/// Longest incomplete escape sequence the parser holds before dropping it.
#[cfg(any(unix, test))]
const MAX_SEQUENCE_LEN: usize = 256;
/// Most OSC payloads kept for one color answer, which has 18.
#[cfg(any(unix, test))]
const MAX_OSC_REPLIES: usize = 32;

/// What the parser does with the next input byte.
#[cfg(any(unix, test))]
#[derive(Debug, Default)]
enum Mode {
    /// Accumulate bytes in `Parser::buf` until they form a complete sequence.
    #[default]
    Sequence,
    /// Collect a bracketed-paste payload until `PASTE_END`.
    Paste(Vec<u8>),
    /// Discard bytes through the next CSI final byte.
    DropCsiTail,
    /// Collect an OSC payload through the next BEL or ST terminator.
    Osc { payload: Vec<u8>, prev_esc: bool },
    /// Discard bytes through the next BEL or ST terminator.
    DropStringTail { prev_esc: bool },
    /// Discard this many more bytes.
    DropBytes(usize),
}

#[cfg(any(unix, test))]
#[derive(Debug, Default)]
pub(crate) struct Parser {
    /// Pending bytes of an incomplete sequence. Empty outside `Mode::Sequence`.
    buf: Vec<u8>,
    mode: Mode,
    /// OSC payloads since the last status report, which ends a color answer.
    osc: Vec<Vec<u8>>,
    /// Answers for the caller to take, in order.
    replies: Vec<TerminalReply>,
}

#[cfg(any(unix, test))]
impl Parser {
    pub(crate) fn new() -> Self {
        Self {
            buf: Vec::with_capacity(128),
            ..Self::default()
        }
    }

    pub(crate) fn advance(&mut self, mut bytes: &[u8]) -> Vec<Event> {
        let mut out = Vec::new();
        while let Some((&b, rest)) = bytes.split_first() {
            match &mut self.mode {
                Mode::Paste(payload) => {
                    let Some(consumed) = extend_paste(payload, bytes) else {
                        break;
                    };
                    out.push(Event::Paste(lossy_utf8(std::mem::take(payload))));
                    self.mode = Mode::Sequence;
                    bytes = &bytes[consumed..];
                    continue;
                }
                Mode::DropCsiTail => {
                    if csi_final_byte(b) {
                        self.mode = Mode::Sequence;
                    }
                }
                Mode::Osc { payload, prev_esc } => {
                    if b == 0x07 || (*prev_esc && b == b'\\') {
                        payload.truncate(payload.len() - usize::from(*prev_esc && b != 0x07));
                        if self.osc.len() < MAX_OSC_REPLIES {
                            self.osc.push(std::mem::take(payload));
                        }
                        self.mode = Mode::Sequence;
                    } else if payload.len() < MAX_SEQUENCE_LEN {
                        payload.push(b);
                        *prev_esc = b == 0x1b;
                    } else {
                        self.mode = Mode::DropStringTail {
                            prev_esc: b == 0x1b,
                        };
                    }
                }
                Mode::DropStringTail { prev_esc } => {
                    if b == 0x07 || (*prev_esc && b == b'\\') {
                        self.mode = Mode::Sequence;
                    } else {
                        *prev_esc = b == 0x1b;
                    }
                }
                Mode::DropBytes(remaining) => {
                    *remaining -= 1;
                    if *remaining == 0 {
                        self.mode = Mode::Sequence;
                    }
                }
                Mode::Sequence => {
                    self.buf.push(b);
                    self.drain_ready(&mut out);
                }
            }
            bytes = rest;
        }
        out
    }

    #[cfg(unix)]
    fn awaiting_escape_tail(&self) -> bool {
        self.buf.first() == Some(&0x1b)
    }

    fn flush_escape_timeout(&mut self) -> Vec<Event> {
        let mut out = Vec::new();
        if self.buf == [0x1b] {
            self.buf.clear();
            out.push(key(KeyCode::Esc, KeyModifiers::empty()));
        } else if self.buf.starts_with(b"\x1b[") {
            self.buf.clear();
            self.mode = Mode::DropCsiTail;
        } else if self.buf.starts_with(b"\x1b_") {
            self.mode = Mode::DropStringTail {
                prev_esc: self.buf.last() == Some(&0x1b),
            };
            self.buf.clear();
        } else if self.buf.starts_with(b"\x1bO") {
            self.buf.clear();
            self.mode = Mode::DropBytes(1);
        } else if self.buf.first() == Some(&0x1b) {
            self.buf.drain(..1);
            out.push(key(KeyCode::Esc, KeyModifiers::empty()));
            self.drain_ready(&mut out);
        }
        out
    }

    fn drain_ready(&mut self, out: &mut Vec<Event>) {
        loop {
            match parse_one(&self.buf) {
                ParseResult::Event { event, consumed } => {
                    self.buf.drain(..consumed);
                    out.push(event);
                }
                ParseResult::NeedMore => {
                    // Real sequences are short. Drop an overlong one, tail
                    // included, as if its escape timeout expired, so garbage
                    // can neither grow the buffer nor be rescanned per byte.
                    if self.buf.len() > MAX_SEQUENCE_LEN {
                        out.extend(self.flush_escape_timeout());
                    }
                    break;
                }
                ParseResult::Enter { mode, consumed } => {
                    // Sequence bytes arrive one at a time, so the mode prefix
                    // completes before any payload reaches this buffer.
                    debug_assert_eq!(self.buf.len(), consumed);
                    self.buf.clear();
                    self.mode = mode;
                    break;
                }
                ParseResult::Probe {
                    supported,
                    consumed,
                } => {
                    self.buf.drain(..consumed);
                    let layers = supported.then_some(0);
                    self.replies.push(TerminalReply::KittyGraphics(layers));
                }
                ParseResult::CellGeometry {
                    width,
                    height,
                    consumed,
                } => {
                    self.buf.drain(..consumed);
                    self.replies
                        .push(TerminalReply::CellPixels((width, height)));
                }
                ParseResult::DeviceAttributes { consumed } => {
                    self.buf.drain(..consumed);
                    self.replies.push(TerminalReply::KittyGraphics(None));
                }
                ParseResult::StatusReport { consumed } => {
                    self.buf.drain(..consumed);
                    let osc = std::mem::take(&mut self.osc);
                    let colors = TerminalColors::from_replies(osc.iter().map(Vec::as_slice));
                    self.replies.push(TerminalReply::Colors(Box::new(colors)));
                }
                ParseResult::Invalid { consumed } => {
                    self.buf.drain(..consumed.clamp(1, self.buf.len()));
                }
            }
        }
    }
}

/// The terminal byte decoder, for the fuzz harness.
#[cfg(all(unix, feature = "harness"))]
#[derive(Default)]
pub struct InputDecoder(Parser);

#[cfg(all(unix, feature = "harness"))]
impl InputDecoder {
    /// Decode `bytes` as one read from the terminal.
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<Event> {
        let events = self.0.advance(bytes);
        self.0.replies.clear();
        events
    }

    /// Resolve a sequence left pending when the escape timeout expires.
    pub fn flush_timeout(&mut self) -> Vec<Event> {
        self.0.flush_escape_timeout()
    }
}

/// Append `input` to a bracketed-paste payload. When the end marker completes,
/// strip it and return how many bytes of `input` it consumed. Each call rescans
/// only the marker-length tail it already saw, so a paste costs O(n) however
/// the terminal chunks it.
#[cfg(any(unix, test))]
fn extend_paste(payload: &mut Vec<u8>, input: &[u8]) -> Option<usize> {
    let seen = payload.len();
    let scan_from = seen.saturating_sub(PASTE_END.len() - 1);
    payload.extend_from_slice(input);
    let end = scan_from + find_subslice(&payload[scan_from..], PASTE_END)?;
    payload.truncate(end);
    Some(end + PASTE_END.len() - seen)
}

#[cfg(any(unix, test))]
fn lossy_utf8(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes)
        .unwrap_or_else(|err| String::from_utf8_lossy(err.as_bytes()).into_owned())
}

#[cfg(any(unix, test))]
#[derive(Debug)]
enum ParseResult {
    Event {
        event: Event,
        consumed: usize,
    },
    NeedMore,
    /// Switch the parser into a streaming mode after `consumed` bytes.
    Enter {
        mode: Mode,
        consumed: usize,
    },
    Probe {
        supported: bool,
        consumed: usize,
    },
    CellGeometry {
        width: u32,
        height: u32,
        consumed: usize,
    },
    DeviceAttributes {
        consumed: usize,
    },
    StatusReport {
        consumed: usize,
    },
    Invalid {
        consumed: usize,
    },
}

#[cfg(any(unix, test))]
fn parse_one(buf: &[u8]) -> ParseResult {
    if buf.is_empty() {
        return ParseResult::NeedMore;
    }
    match buf[0] {
        0x1b => parse_escape(buf),
        b'\r' => event(key(KeyCode::Enter, KeyModifiers::empty()), 1),
        b'\t' => event(key(KeyCode::Tab, KeyModifiers::empty()), 1),
        0x7f => event(key(KeyCode::Backspace, KeyModifiers::empty()), 1),
        c @ 0x01..=0x1a => event(
            key(
                KeyCode::Char((c - 0x01 + b'a') as char),
                KeyModifiers::CONTROL,
            ),
            1,
        ),
        c @ 0x1c..=0x1f => event(
            key(
                KeyCode::Char(['\\', ']', '^', '_'][usize::from(c - 0x1c)]),
                KeyModifiers::CONTROL,
            ),
            1,
        ),
        0x00 => event(key(KeyCode::Char(' '), KeyModifiers::CONTROL), 1),
        _ => parse_utf8_key(buf),
    }
}

#[cfg(any(unix, test))]
fn parse_escape(buf: &[u8]) -> ParseResult {
    if buf.len() == 1 {
        return ParseResult::NeedMore;
    }
    match buf[1] {
        b'[' => parse_csi(buf),
        b']' => ParseResult::Enter {
            mode: Mode::Osc {
                payload: Vec::new(),
                prev_esc: false,
            },
            consumed: 2,
        },
        b'_' => parse_kitty_response(buf),
        b'O' => parse_ss3(buf),
        0x1b => event(key(KeyCode::Esc, KeyModifiers::empty()), 1),
        _ => match parse_one(&buf[1..]) {
            ParseResult::Event {
                mut event,
                consumed,
            } => {
                if let Event::Key(k) = &mut event {
                    k.modifiers |= KeyModifiers::ALT;
                }
                ParseResult::Event {
                    event,
                    consumed: consumed + 1,
                }
            }
            ParseResult::NeedMore => ParseResult::NeedMore,
            ParseResult::Invalid { consumed } => invalid(consumed + 1),
            ParseResult::Enter { consumed, .. }
            | ParseResult::Probe { consumed, .. }
            | ParseResult::CellGeometry { consumed, .. }
            | ParseResult::StatusReport { consumed }
            | ParseResult::DeviceAttributes { consumed } => invalid(consumed + 1),
        },
    }
}

#[cfg(any(unix, test))]
fn parse_ss3(buf: &[u8]) -> ParseResult {
    if buf.len() < 3 {
        return ParseResult::NeedMore;
    }
    let code = match buf[2] {
        b'D' => KeyCode::Left,
        b'C' => KeyCode::Right,
        b'A' => KeyCode::Up,
        b'B' => KeyCode::Down,
        b'H' => KeyCode::Home,
        b'F' => KeyCode::End,
        b'P'..=b'S' => KeyCode::F(1 + buf[2] - b'P'),
        _ => return invalid(3),
    };
    event(key(code, KeyModifiers::empty()), 3)
}

#[cfg(any(unix, test))]
fn parse_csi(buf: &[u8]) -> ParseResult {
    if buf.len() < 3 {
        return ParseResult::NeedMore;
    }
    if buf.starts_with(PASTE_START) {
        return ParseResult::Enter {
            mode: Mode::Paste(Vec::new()),
            consumed: PASTE_START.len(),
        };
    }
    if buf[2] == b'<' {
        return parse_sgr_mouse(buf);
    }
    if buf[2] == b'M' {
        return parse_normal_mouse(buf);
    }
    if buf[2] == b'[' {
        return parse_linux_console_fkey(buf);
    }

    let Some(final_idx) = csi_final_index(buf) else {
        return ParseResult::NeedMore;
    };
    let final_byte = buf[final_idx];
    let params = &buf[2..final_idx];
    let consumed = final_idx + 1;

    match final_byte {
        b'A' | b'B' | b'C' | b'D' | b'H' | b'F' => {
            let code = match final_byte {
                b'A' => KeyCode::Up,
                b'B' => KeyCode::Down,
                b'C' => KeyCode::Right,
                b'D' => KeyCode::Left,
                b'H' => KeyCode::Home,
                b'F' => KeyCode::End,
                _ => unreachable!(),
            };
            let mods = csi_trailing_modifier(params);
            event(key(code, mods), consumed)
        }
        b'Z' => event(key(KeyCode::BackTab, KeyModifiers::SHIFT), consumed),
        b'I' => event(Event::FocusGained, consumed),
        b'O' => event(Event::FocusLost, consumed),
        b'~' => parse_special_key(params, consumed),
        b'P' => event(key(KeyCode::F(1), csi_trailing_modifier(params)), consumed),
        b'Q' => event(key(KeyCode::F(2), csi_trailing_modifier(params)), consumed),
        b'R' => event(key(KeyCode::F(3), csi_trailing_modifier(params)), consumed),
        b'S' => event(key(KeyCode::F(4), csi_trailing_modifier(params)), consumed),
        b'M' => parse_rxvt_mouse(params, consumed),
        b'u' => parse_csi_u(params, consumed),
        b't' => parse_cell_geometry(params, consumed),
        b'n' if params == b"0" => ParseResult::StatusReport { consumed },
        b'c' if params.starts_with(b"?") => ParseResult::DeviceAttributes { consumed },
        _ => invalid(consumed),
    }
}

#[cfg(any(unix, test))]
fn parse_cell_geometry(params: &[u8], consumed: usize) -> ParseResult {
    let Some(values) = std::str::from_utf8(params).ok() else {
        return invalid(consumed);
    };
    let mut parts = values.split(';');
    let (Some("6"), Some(height), Some(width), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return invalid(consumed);
    };
    match (height.parse::<u32>(), width.parse::<u32>()) {
        (Ok(height @ 1..=512), Ok(width @ 1..=512)) => ParseResult::CellGeometry {
            width,
            height,
            consumed,
        },
        _ => invalid(consumed),
    }
}

#[cfg(any(unix, test))]
fn parse_linux_console_fkey(buf: &[u8]) -> ParseResult {
    if buf.len() < 4 {
        return ParseResult::NeedMore;
    }
    match buf[3] {
        b'A'..=b'E' => event(key(KeyCode::F(1 + buf[3] - b'A'), KeyModifiers::empty()), 4),
        _ => invalid(4),
    }
}

#[cfg(any(unix, test))]
fn parse_kitty_response(buf: &[u8]) -> ParseResult {
    if let Some(end) = find_subslice(&buf[2..], b"\x1b\\") {
        let consumed = end + 4;
        let payload = &buf[2..consumed - 2];
        let supported = payload.starts_with(b"Gi=16777214;") && payload.ends_with(b"OK");
        return ParseResult::Probe {
            supported,
            consumed,
        };
    }
    ParseResult::NeedMore
}

#[cfg(any(unix, test))]
fn parse_sgr_mouse(buf: &[u8]) -> ParseResult {
    let Some(final_idx) = buf.iter().position(|&b| b == b'M' || b == b'm') else {
        return ParseResult::NeedMore;
    };
    let consumed = final_idx + 1;
    let s = match std::str::from_utf8(&buf[3..final_idx]) {
        Ok(s) => s,
        Err(_) => return invalid(consumed),
    };
    let mut parts = s.split(';');
    let Some(cb) = parts.next().and_then(|s| s.parse::<u8>().ok()) else {
        return invalid(consumed);
    };
    let Some(cx) = parts.next().and_then(|s| s.parse::<u16>().ok()) else {
        return invalid(consumed);
    };
    let Some(cy) = parts.next().and_then(|s| s.parse::<u16>().ok()) else {
        return invalid(consumed);
    };
    let Some((mut kind, modifiers)) = parse_mouse_cb(cb) else {
        return invalid(consumed);
    };
    if buf[final_idx] == b'm' {
        if let MouseEventKind::Down(button) = kind {
            kind = MouseEventKind::Up(button);
        }
    }
    event(
        Event::Mouse(MouseEvent {
            kind,
            column: cx.saturating_sub(1),
            row: cy.saturating_sub(1),
            modifiers,
        }),
        consumed,
    )
}

#[cfg(any(unix, test))]
fn parse_normal_mouse(buf: &[u8]) -> ParseResult {
    if buf.len() < 6 {
        return ParseResult::NeedMore;
    }
    let Some(cb) = buf[3].checked_sub(32) else {
        return invalid(6);
    };
    let Some((kind, modifiers)) = parse_mouse_cb(cb) else {
        return invalid(6);
    };
    event(
        Event::Mouse(MouseEvent {
            kind,
            column: u16::from(buf[4].saturating_sub(32)).saturating_sub(1),
            row: u16::from(buf[5].saturating_sub(32)).saturating_sub(1),
            modifiers,
        }),
        6,
    )
}

#[cfg(any(unix, test))]
fn parse_rxvt_mouse(params: &[u8], consumed: usize) -> ParseResult {
    let s = match std::str::from_utf8(params) {
        Ok(s) => s,
        Err(_) => return invalid(consumed),
    };
    let mut parts = s.split(';');
    let Some(raw_cb) = parts.next().and_then(|s| s.parse::<u8>().ok()) else {
        return invalid(consumed);
    };
    let Some(cb) = raw_cb.checked_sub(32) else {
        return invalid(consumed);
    };
    let Some((kind, modifiers)) = parse_mouse_cb(cb) else {
        return invalid(consumed);
    };
    let Some(cx) = parts.next().and_then(|s| s.parse::<u16>().ok()) else {
        return invalid(consumed);
    };
    let Some(cy) = parts.next().and_then(|s| s.parse::<u16>().ok()) else {
        return invalid(consumed);
    };
    event(
        Event::Mouse(MouseEvent {
            kind,
            column: cx.saturating_sub(1),
            row: cy.saturating_sub(1),
            modifiers,
        }),
        consumed,
    )
}

#[cfg(any(unix, test))]
fn parse_special_key(params: &[u8], consumed: usize) -> ParseResult {
    let s = match std::str::from_utf8(params) {
        Ok(s) => s,
        Err(_) => return invalid(consumed),
    };
    let mut parts = s.split(';');
    let Some(first) = parts.next().and_then(|s| s.parse::<u8>().ok()) else {
        return invalid(consumed);
    };
    let mods = parts
        .next()
        .and_then(parse_modifier)
        .unwrap_or_else(KeyModifiers::empty);
    let code = match first {
        1 | 7 => KeyCode::Home,
        2 => KeyCode::Insert,
        3 => KeyCode::Delete,
        4 | 8 => KeyCode::End,
        5 => KeyCode::PageUp,
        6 => KeyCode::PageDown,
        v @ 11..=15 => KeyCode::F(v - 10),
        v @ 17..=21 => KeyCode::F(v - 11),
        v @ 23..=26 => KeyCode::F(v - 12),
        v @ 28..=29 => KeyCode::F(v - 13),
        v @ 31..=34 => KeyCode::F(v - 14),
        _ => return invalid(consumed),
    };
    event(key(code, mods), consumed)
}

#[cfg(any(unix, test))]
fn parse_csi_u(params: &[u8], consumed: usize) -> ParseResult {
    let s = match std::str::from_utf8(params) {
        Ok(s) => s,
        Err(_) => return invalid(consumed),
    };
    let mut parts = s.split(';');
    let Some(codepoint_value) = parts
        .next()
        .and_then(|s| s.split(':').next())
        .and_then(|s| s.parse::<u32>().ok())
    else {
        return invalid(consumed);
    };
    let Some(codepoint) = char::from_u32(codepoint_value) else {
        return invalid(consumed);
    };
    let mods = parts
        .next()
        .and_then(|s| s.split(':').next())
        .and_then(parse_modifier)
        .unwrap_or_else(KeyModifiers::empty);
    let code = if mods.contains(KeyModifiers::CONTROL)
        && (1..=26).contains(&codepoint_value)
        && !matches!(codepoint_value, 9 | 13)
    {
        KeyCode::Char((b'a' + codepoint_value as u8 - 1) as char)
    } else {
        match codepoint_value {
            9 if mods.contains(KeyModifiers::SHIFT) => KeyCode::BackTab,
            9 => KeyCode::Tab,
            10 | 13 => KeyCode::Enter,
            27 => KeyCode::Esc,
            127 => KeyCode::Backspace,
            _ => KeyCode::Char(codepoint),
        }
    };
    event(key(code, mods), consumed)
}

#[cfg(any(unix, test))]
fn parse_mouse_cb(cb: u8) -> Option<(MouseEventKind, KeyModifiers)> {
    let button_number = (cb & 0b0000_0011) | ((cb & 0b1100_0000) >> 4);
    let dragging = cb & 0b0010_0000 == 0b0010_0000;
    let kind = match (button_number, dragging) {
        (0, false) => MouseEventKind::Down(MouseButton::Left),
        (1, false) => MouseEventKind::Down(MouseButton::Middle),
        (2, false) => MouseEventKind::Down(MouseButton::Right),
        (0, true) => MouseEventKind::Drag(MouseButton::Left),
        (1, true) => MouseEventKind::Drag(MouseButton::Middle),
        (2, true) => MouseEventKind::Drag(MouseButton::Right),
        (3, false) => MouseEventKind::Up(MouseButton::Left),
        (3, true) | (4, true) | (5, true) => MouseEventKind::Moved,
        (4, false) => MouseEventKind::ScrollUp,
        (5, false) => MouseEventKind::ScrollDown,
        (6, false) => MouseEventKind::ScrollLeft,
        (7, false) => MouseEventKind::ScrollRight,
        _ => return None,
    };
    let mut modifiers = KeyModifiers::empty();
    if cb & 0b0000_0100 != 0 {
        modifiers |= KeyModifiers::SHIFT;
    }
    if cb & 0b0000_1000 != 0 {
        modifiers |= KeyModifiers::ALT;
    }
    if cb & 0b0001_0000 != 0 {
        modifiers |= KeyModifiers::CONTROL;
    }
    Some((kind, modifiers))
}

#[cfg(any(unix, test))]
fn parse_utf8_key(buf: &[u8]) -> ParseResult {
    let width = utf8_width(buf[0]);
    if width == 0 {
        return invalid(1);
    }
    let s = match std::str::from_utf8(&buf[..width.min(buf.len())]) {
        Ok(s) => s,
        // Wait only while the bytes so far can still form a scalar, so a
        // stray lead byte never swallows the escape sequence after it.
        Err(error) if error.error_len().is_none() => return ParseResult::NeedMore,
        Err(_) => return invalid(1),
    };
    let Some(ch) = s.chars().next() else {
        return invalid(1);
    };
    let mods = if ch.is_uppercase() {
        KeyModifiers::SHIFT
    } else {
        KeyModifiers::empty()
    };
    event(key(KeyCode::Char(ch), mods), width)
}

#[cfg(any(unix, test))]
fn utf8_width(first: u8) -> usize {
    match first {
        0x00..=0x7f => 1,
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => 0,
    }
}

#[cfg(any(unix, test))]
fn csi_final_index(buf: &[u8]) -> Option<usize> {
    buf.iter()
        .enumerate()
        .skip(2)
        .find_map(|(i, &b)| csi_final_byte(b).then_some(i))
}

#[cfg(any(unix, test))]
fn csi_final_byte(b: u8) -> bool {
    (0x40..=0x7e).contains(&b)
}

#[cfg(any(unix, test))]
fn csi_trailing_modifier(params: &[u8]) -> KeyModifiers {
    std::str::from_utf8(params)
        .ok()
        .and_then(|s| s.rsplit(';').next())
        .and_then(parse_modifier)
        .unwrap_or_else(KeyModifiers::empty)
}

#[cfg(any(unix, test))]
fn parse_modifier(s: &str) -> Option<KeyModifiers> {
    let n = s.parse::<u8>().ok()?;
    let mut out = KeyModifiers::empty();
    let bits = n.checked_sub(1)?;
    if bits & 1 != 0 {
        out |= KeyModifiers::SHIFT;
    }
    if bits & 2 != 0 {
        out |= KeyModifiers::ALT;
    }
    if bits & 4 != 0 {
        out |= KeyModifiers::CONTROL;
    }
    if bits & 8 != 0 {
        out |= KeyModifiers::SUPER;
    }
    Some(out)
}

#[cfg(any(unix, test))]
fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

#[cfg(any(unix, test))]
fn key(code: KeyCode, modifiers: KeyModifiers) -> Event {
    Event::Key(KeyEvent {
        code,
        modifiers,
        kind: KeyEventKind::Press,
        state: KeyEventState::NONE,
    })
}

#[cfg(any(unix, test))]
fn event(event: Event, consumed: usize) -> ParseResult {
    ParseResult::Event { event, consumed }
}

#[cfg(any(unix, test))]
fn invalid(consumed: usize) -> ParseResult {
    ParseResult::Invalid { consumed }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    use std::io::Write;
    #[cfg(unix)]
    use std::os::fd::{FromRawFd, RawFd};

    #[cfg(unix)]
    fn terminal_reader_test_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
        LOCK.get_or_init(|| std::sync::Mutex::new(()))
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    #[cfg(unix)]
    fn pipe_terminal_input() -> (TerminalInput, TerminalReplies, std::fs::File, [RawFd; 3]) {
        let mut input_fds = [0; 2];
        assert_eq!(unsafe { libc::pipe(input_fds.as_mut_ptr()) }, 0);
        let input_fd = input_fds[0];
        let writer = unsafe { std::fs::File::from_raw_fd(input_fds[1]) };
        let (input, replies) =
            TerminalInput::spawn_from_fd(input_fd).expect("spawn pipe-backed input");
        let shutdown_fds = input.shutdown.as_ref().unwrap().pipe_fds();
        (
            input,
            replies,
            writer,
            [input_fd, shutdown_fds.0, shutdown_fds.1],
        )
    }

    #[cfg(unix)]
    fn assert_fd_closed(fd: RawFd) {
        assert_eq!(unsafe { libc::fcntl(fd, libc::F_GETFD) }, -1);
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::EBADF));
    }

    #[cfg(unix)]
    fn wait_until_pipe_consumed(fd: RawFd) {
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        loop {
            let mut available = 0;
            assert_eq!(
                unsafe { libc::ioctl(fd, libc::FIONREAD, &mut available) },
                0
            );
            if available == 0 {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "terminal reader did not consume buffered bytes"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[cfg(unix)]
    fn recv_with_timeout(input: &mut TerminalInput) -> Option<Event> {
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        loop {
            match input.try_recv() {
                Ok(event) => return Some(event),
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => return None,
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "terminal reader did not produce an event or close"
                    );
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        }
    }

    fn keys_text(events: &[Event]) -> String {
        events
            .iter()
            .filter_map(|ev| match ev {
                Event::Key(k) => match k.code {
                    KeyCode::Char(c) => Some(c),
                    _ => None,
                },
                _ => None,
            })
            .collect()
    }

    #[test]
    fn split_sgr_mouse_waits_for_tail() {
        let mut p = Parser::new();
        assert!(p.advance(b"\x1b").is_empty());
        let events = p.advance(b"[<32;3;40M");
        assert_eq!(events.len(), 1);
        assert!(matches!(events[0], Event::Mouse(_)));
        assert_eq!(keys_text(&events), "");
    }

    #[test]
    fn incomplete_csi_timeout_does_not_emit_tail_text() {
        let mut p = Parser::new();
        assert!(p.advance(b"\x1b[").is_empty());
        let events = p.flush_escape_timeout();
        assert!(events.is_empty());
        assert!(p.advance(b"<32;3;40M").is_empty());
    }

    #[test]
    fn overlong_sequence_is_dropped_without_typing_its_tail() {
        for prefix in [&b"\x1b["[..], b"\x1b[<", b"\x1b_"] {
            let mut p = Parser::new();
            let mut stream = prefix.to_vec();
            stream.extend(std::iter::repeat_n(b'1', 100_000));
            assert!(p.advance(&stream).is_empty());
            assert!(p.buf.len() <= MAX_SEQUENCE_LEN, "{prefix:?}");
            let terminator: &[u8] = if prefix == b"\x1b_" { b"\x1b\\" } else { b"M" };
            assert!(p.advance(terminator).is_empty(), "{prefix:?}");
            assert_eq!(keys_text(&p.advance(b"z")), "z", "{prefix:?}");
        }
    }

    #[test]
    fn stray_utf8_lead_byte_does_not_swallow_following_input() {
        let mut p = Parser::new();
        assert!(p.advance(b"\xf3\x1b]\x07").is_empty());
        assert_eq!(keys_text(&p.advance(b"z")), "z");

        let mut p = Parser::new();
        assert!(p.advance(b"\xe7").is_empty());
        assert!(p.advance(b"\x1b").is_empty());
        let events = p.flush_escape_timeout();
        assert!(matches!(
            events.as_slice(),
            [Event::Key(KeyEvent {
                code: KeyCode::Esc,
                ..
            })]
        ));
    }

    #[test]
    fn unknown_csi_is_swallowed() {
        let mut p = Parser::new();
        let events = p.advance(b"\x1b[?25h");
        assert!(events.is_empty());
        assert_eq!(keys_text(&events), "");
    }

    #[cfg(unix)]
    fn reply_within(
        replies: &mut TerminalReplies,
        kitty_probe_pending: bool,
        limit: Duration,
    ) -> Option<TerminalReply> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        rt.block_on(async {
            tokio::time::timeout(limit, replies.recv(kitty_probe_pending))
                .await
                .ok()
        })
    }

    #[cfg(unix)]
    #[test]
    fn pipe_backed_cell_query_preserves_user_input() {
        let _lock = terminal_reader_test_lock();
        let (mut input, mut replies, mut writer, _) = pipe_terminal_input();
        writer.write_all(b"z\x1b[6;24;12t").unwrap();
        assert_eq!(
            reply_within(&mut replies, false, Duration::from_secs(1)),
            Some(TerminalReply::CellPixels((12, 24)))
        );
        assert_eq!(keys_text(&[recv_with_timeout(&mut input).unwrap()]), "z");
    }

    /// The graphics layers for a session whose `allow-passthrough` is
    /// `passthrough` and whose one client has `termname` and `termtype`.
    #[cfg(unix)]
    fn single_client_layers(passthrough: &str, termname: &str, termtype: &str) -> Option<u8> {
        let listing = format!("{passthrough}\n0\t1\t{termname}\t{termtype}\t0\t1:1:");
        tmux_kitty_layers(&tmux_viewing_client(&listing)?, None)
    }

    #[cfg(unix)]
    #[test]
    fn tmux_client_info_detects_kitty_capable_terminals_with_passthrough() {
        assert_eq!(single_client_layers("all", "xterm-ghostty", ""), Some(1));
        assert_eq!(single_client_layers("on", "xterm-kitty", ""), Some(1));
        assert_eq!(
            single_client_layers("all", "xterm-256color", "ghostty 1.4.0"),
            Some(1)
        );
        assert_eq!(single_client_layers("off", "xterm-ghostty", ""), None);
        assert_eq!(single_client_layers("all", "xterm-256color", ""), None);
        assert_eq!(
            single_client_layers("all", "xterm-256color", "WezTerm 20240203"),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn tmux_viewers_detect_additions_even_when_another_client_stays_attached() {
        let mut viewers = Vec::new();
        let first = "0\t10\txterm-kitty\t\t100:1";
        let second = "0\t30\txterm-kitty\t\t300:3";
        assert!(update_viewers(&mut viewers, &format!("all\n{first}")));
        assert!(!update_viewers(
            &mut viewers,
            "all\n0\t20\txterm-kitty\t\t100:1\n1\t21\tunknown\t\t200:2"
        ));
        assert!(update_viewers(
            &mut viewers,
            &format!("all\n{first}\n{second}")
        ));
        assert!(!update_viewers(
            &mut viewers,
            &format!("all\n{second}\n{first}")
        ));
        assert!(!update_viewers(&mut viewers, &format!("all\n{first}")));
        assert!(update_viewers(
            &mut viewers,
            "all\n0\t40\txterm-kitty\t\t100:4:"
        ));
        assert!(update_viewers(
            &mut viewers,
            "all\n0\t40\txterm-kitty\t\t100:4:outer"
        ));
    }

    #[cfg(unix)]
    #[test]
    fn tmux_graphics_follow_the_most_recent_terminal_not_control_clients() {
        let layers = |listing: &str| tmux_kitty_layers(&tmux_viewing_client(listing)?, None);
        let listing = "all\n\
            0\t300\txterm-256color\tghostty 1.4.0\t0\t1:1:\n\
            0\t100\txterm-256color\t\t0\t2:2:\n\
            1\t400\tunknown\t\t0\t3:3:\n";
        assert_eq!(layers(listing), Some(1));
        assert_eq!(
            layers("on\n0\t300\txterm-256color\t\t0\t1:1:\n1\t400\txterm-kitty\t\t0\t2:2:\n"),
            None
        );
        assert_eq!(
            tmux_viewing_client("all\n1\t400\txterm-kitty\t\t0\t1:1:\n"),
            None
        );
        assert_eq!(tmux_viewing_client(""), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_tmux_client_reaches_kitty_graphics_through_its_own_tmux() {
        let layers = |client: &str, outer| {
            tmux_kitty_layers(&tmux_viewing_client(&format!("all\n{client}"))?, outer)
        };
        let nested = "0\t1\ttmux-256color\ttmux next-3.9\t0\t1:1:";
        assert_eq!(layers(nested, Some("TERM_PROGRAM=ghostty\n")), Some(2));
        assert_eq!(layers(nested, Some("TERM_PROGRAM=WezTerm\n")), None);
        assert_eq!(layers(nested, Some("-TERM_PROGRAM\n")), None);
        assert_eq!(layers(nested, None), None);
        let wezterm = "0\t1\txterm-256color\tWezTerm 20240203\t0\t1:1:";
        assert_eq!(layers(wezterm, Some("TERM_PROGRAM=ghostty\n")), None);
    }

    #[cfg(unix)]
    #[test]
    fn an_agent_mux_portal_reaches_kitty_graphics_without_its_terminal_type() {
        let layers = |client: &str| {
            tmux_kitty_layers(
                &tmux_viewing_client(&format!("all\n{client}"))?,
                Some("TERM_PROGRAM=ghostty\n"),
            )
        };
        assert_eq!(layers("0\t1\ttmux-256color\t\t1\t1:1:"), Some(2));
        assert_eq!(layers("0\t1\ttmux-256color\t\t0\t1:1:"), None);
    }

    #[cfg(unix)]
    #[test]
    fn pipe_backed_kitty_probe_preserves_user_input() {
        let _lock = terminal_reader_test_lock();
        let (mut input, mut replies, mut writer, _) = pipe_terminal_input();
        writer.write_all(b"z\x1b_Gi=16777214;OK\x1b\\").unwrap();
        assert_eq!(
            reply_within(&mut replies, true, Duration::from_secs(1)),
            Some(TerminalReply::KittyGraphics(Some(0)))
        );
        assert_eq!(keys_text(&[recv_with_timeout(&mut input).unwrap()]), "z");
        assert!(input.try_recv().is_err());
    }

    #[cfg(unix)]
    #[test]
    fn pipe_backed_kitty_probe_fence_reports_unsupported() {
        let _lock = terminal_reader_test_lock();
        let (_input, mut replies, mut writer, _) = pipe_terminal_input();
        writer.write_all(b"\x1b[?62;4c").unwrap();
        assert_eq!(
            reply_within(&mut replies, true, Duration::from_secs(1)),
            Some(TerminalReply::KittyGraphics(None))
        );
    }

    #[cfg(unix)]
    #[test]
    fn pipe_backed_kitty_probe_fence_after_reply_keeps_support() {
        let _lock = terminal_reader_test_lock();
        let (_input, mut replies, mut writer, _) = pipe_terminal_input();
        writer
            .write_all(b"\x1b_Gi=16777214;OK\x1b\\\x1b[?62;4c")
            .unwrap();
        assert_eq!(
            reply_within(&mut replies, true, Duration::from_secs(1)),
            Some(TerminalReply::KittyGraphics(Some(0)))
        );
    }

    #[cfg(unix)]
    #[test]
    fn pipe_backed_unanswered_kitty_probe_leaves_input_flowing() {
        let _lock = terminal_reader_test_lock();
        let (mut input, mut replies, mut writer, _) = pipe_terminal_input();
        writer.write_all(b"z").unwrap();
        assert_eq!(keys_text(&[recv_with_timeout(&mut input).unwrap()]), "z");
        assert_eq!(
            reply_within(&mut replies, true, Duration::from_millis(50)),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn pipe_backed_settled_kitty_probe_ignores_later_answers() {
        let _lock = terminal_reader_test_lock();
        let (_input, mut replies, mut writer, _) = pipe_terminal_input();
        writer.write_all(b"\x1b_Gi=16777214;OK\x1b\\").unwrap();
        assert_eq!(
            reply_within(&mut replies, false, Duration::from_millis(50)),
            None
        );
        writer.write_all(b"\x1b[6;24;12t").unwrap();
        assert_eq!(
            reply_within(&mut replies, false, Duration::from_secs(1)),
            Some(TerminalReply::CellPixels((12, 24)))
        );
    }

    #[test]
    fn function_keys_follow_vt220_codes() {
        let codes = [
            11, 12, 13, 14, 15, 17, 18, 19, 20, 21, 23, 24, 25, 26, 28, 29, 31, 32, 33, 34,
        ];
        for (n, code) in (1..=20).zip(codes) {
            let events = Parser::new().advance(format!("\x1b[{code};5~").as_bytes());
            assert_eq!(
                events,
                [key(KeyCode::F(n), KeyModifiers::CONTROL)],
                "CSI {code} ~"
            );
        }
    }

    #[test]
    fn device_attributes_reply_is_consumed_without_typing_into_prompt() {
        let mut p = Parser::new();
        assert_eq!(keys_text(&p.advance(b"a\x1b[?62;4;22cb")), "ab");
        assert_eq!(p.replies, [TerminalReply::KittyGraphics(None)]);
    }

    #[test]
    fn cell_pixel_geometry_reply_is_consumed_without_typing_into_prompt() {
        let mut p = Parser::new();
        assert!(p.advance(b"\x1b[6;24;").is_empty());
        assert_eq!(keys_text(&p.advance(b"12tx")), "x");
        assert!(p.advance(b"\x1b[6;0;12t").is_empty());
        assert_eq!(p.replies, [TerminalReply::CellPixels((12, 24))]);
    }

    #[test]
    fn kitty_probe_response_is_consumed_without_typing_into_prompt() {
        let mut p = Parser::new();
        assert!(p.advance(b"x\x1b_Gi=16777214;").len() == 1);
        assert!(p.advance(b"OK\x1b\\y").len() == 1);
        assert!(p.advance(b"\x1b_Gi=16777214;ENOENT\x1b\\").is_empty());
        assert!(p.advance(b"\x1b_Gi=22;OK\x1b\\").is_empty());
        let answers = [Some(0), None, None].map(TerminalReply::KittyGraphics);
        assert_eq!(p.replies, answers);
    }

    #[test]
    fn color_probe_replies_keep_keys_typed_around_them() {
        let mut p = Parser::new();
        let events = p.advance(
            b"ab\x1b]10;rgb:ffff/ffff/ffff\x1b\\\x1b]11;rgb:0000/0000/0000\x07\
              \x1b]4;1;rgb:cd/00/00\x07\x1b[0ncd",
        );
        assert_eq!(keys_text(&events), "abcd");
        assert_eq!(events.len(), 4);
        let Some(TerminalReply::Colors(colors)) = p.replies.pop() else {
            panic!("no colors: {:?}", p.replies);
        };
        assert_eq!(colors.fg, Some((255, 255, 255)));
        assert_eq!(colors.light, Some(false));
        assert_eq!(colors.ansi[1], Some((205, 0, 0)));
    }

    #[test]
    fn osc_sequence_is_swallowed() {
        let mut p = Parser::new();
        assert!(p.advance(b"\x1b]0;title\x07").is_empty());
    }

    #[test]
    fn split_osc_timeout_does_not_emit_tail_text() {
        let mut p = Parser::new();
        assert!(p.advance(b"\x1b]").is_empty());
        assert!(p.flush_escape_timeout().is_empty());
        assert!(p.advance(b"0;title\x07").is_empty());
    }

    #[test]
    fn linux_console_fkey_sequence_is_parsed() {
        let mut p = Parser::new();
        assert!(matches!(
            p.advance(b"\x1b[[A").as_slice(),
            [Event::Key(KeyEvent {
                code: KeyCode::F(1),
                ..
            })]
        ));
    }

    #[test]
    fn csi_u_shift_enter_is_parsed_as_enter() {
        let mut p = Parser::new();
        assert!(matches!(
            p.advance(b"\x1b[13;2u").as_slice(),
            [Event::Key(KeyEvent {
                code: KeyCode::Enter,
                modifiers,
                ..
            })] if modifiers.contains(KeyModifiers::SHIFT)
        ));
    }

    #[test]
    fn csi_u_shift_tab_is_parsed_as_backtab() {
        let mut p = Parser::new();
        assert!(matches!(
            p.advance(b"\x1b[9;2u").as_slice(),
            [Event::Key(KeyEvent {
                code: KeyCode::BackTab,
                modifiers,
                ..
            })] if modifiers.contains(KeyModifiers::SHIFT)
        ));
        // Unshifted tab must stay Tab.
        assert!(matches!(
            p.advance(b"\x1b[9u").as_slice(),
            [Event::Key(KeyEvent {
                code: KeyCode::Tab,
                ..
            })]
        ));
    }

    #[test]
    fn csi_u_ctrl_j_and_k_are_parsed_as_control_letters() {
        let mut p = Parser::new();
        assert!(matches!(
            p.advance(b"\x1b[10;5u").as_slice(),
            [Event::Key(KeyEvent {
                code: KeyCode::Char('j'),
                modifiers,
                ..
            })] if modifiers.contains(KeyModifiers::CONTROL)
        ));
        assert!(matches!(
            p.advance(b"\x1b[11;5u").as_slice(),
            [Event::Key(KeyEvent {
                code: KeyCode::Char('k'),
                modifiers,
                ..
            })] if modifiers.contains(KeyModifiers::CONTROL)
        ));
    }

    #[test]
    fn csi_u_ctrl_enter_is_parsed_as_enter() {
        let mut p = Parser::new();
        assert!(matches!(
            p.advance(b"\x1b[13;5u").as_slice(),
            [Event::Key(KeyEvent {
                code: KeyCode::Enter,
                modifiers,
                ..
            })] if modifiers.contains(KeyModifiers::CONTROL)
        ));
    }

    #[test]
    fn csi_u_cmd_z_and_cmd_shift_z_preserve_super() {
        let mut p = Parser::new();
        assert!(matches!(
            p.advance(b"\x1b[122;9u").as_slice(),
            [Event::Key(KeyEvent {
                code: KeyCode::Char('z'),
                modifiers,
                ..
            })] if modifiers.contains(KeyModifiers::SUPER)
                && !modifiers.contains(KeyModifiers::SHIFT)
        ));
        assert!(matches!(
            p.advance(b"\x1b[122;10u").as_slice(),
            [Event::Key(KeyEvent {
                code: KeyCode::Char('z'),
                modifiers,
                ..
            })] if modifiers.contains(KeyModifiers::SUPER)
                && modifiers.contains(KeyModifiers::SHIFT)
        ));
    }

    #[test]
    fn legacy_ctrl_underscore_reads_as_ctrl_underscore() {
        let mut p = Parser::new();
        assert!(matches!(
            p.advance(b"\x1f").as_slice(),
            [Event::Key(KeyEvent {
                code: KeyCode::Char('_'),
                modifiers: KeyModifiers::CONTROL,
                ..
            })]
        ));
    }

    #[test]
    fn escape_timeout_emits_real_escape() {
        let mut p = Parser::new();
        assert!(p.advance(b"\x1b").is_empty());
        let events = p.flush_escape_timeout();
        assert_eq!(events.len(), 1);
        assert!(matches!(
            events[0],
            Event::Key(KeyEvent {
                code: KeyCode::Esc,
                ..
            })
        ));
    }

    #[test]
    fn split_bracketed_paste_waits_for_end() {
        let mut p = Parser::new();
        assert!(p.advance(b"\x1b[200~hello").is_empty());
        let events = p.advance(b" world\x1b[201~");
        assert_eq!(events, vec![Event::Paste("hello world".into())]);
    }

    #[test]
    fn bracketed_paste_preserves_unicode_split_inside_a_scalar() {
        let text = "e\u{301}中👩\u{200d}💻9\u{fe0f}🇨🇦";
        let input = format!("\x1b[200~{text}\x1b[201~").into_bytes();
        let split = b"\x1b[200~e".len() + 1;
        let mut p = Parser::new();

        assert!(p.advance(&input[..split]).is_empty());
        assert_eq!(p.advance(&input[split..]), vec![Event::Paste(text.into())]);
    }

    #[test]
    fn bracketed_paste_survives_every_chunk_split() {
        let payload = "a\x1b[A\x1b[201b\x1b";
        let input = format!("\x1b[200~{payload}\x1b[201~z");
        for split in 0..=input.len() {
            let mut p = Parser::new();
            let mut events = p.advance(&input.as_bytes()[..split]);
            events.extend(p.advance(&input.as_bytes()[split..]));
            assert_eq!(
                events.first(),
                Some(&Event::Paste(payload.into())),
                "split {split}"
            );
            assert_eq!(keys_text(&events[1..]), "z", "split {split}");
        }
    }

    #[test]
    fn bracketed_paste_survives_byte_at_a_time_input() {
        let payload = "e\u{301}中👩\u{200d}💻\x1b[201b\x1b";
        let input = format!("\x1b[200~{payload}\x1b[201~z");
        let mut p = Parser::new();
        let mut events = Vec::new();
        for byte in input.as_bytes() {
            events.extend(p.advance(std::slice::from_ref(byte)));
        }
        assert_eq!(events[0], Event::Paste(payload.into()));
        assert_eq!(keys_text(&events[1..]), "z");
    }

    #[test]
    fn empty_and_consecutive_bracketed_pastes_stay_separate() {
        let mut p = Parser::new();
        assert_eq!(
            p.advance(b"\x1b[200~\x1b[201~\x1b[200~hello\x1b[201~"),
            vec![Event::Paste(String::new()), Event::Paste("hello".into())]
        );
    }

    #[test]
    fn bracketed_paste_replaces_invalid_utf8() {
        let mut p = Parser::new();
        assert_eq!(
            p.advance(b"\x1b[200~a\xff\xe4\xb8\x1b[201~"),
            vec![Event::Paste("a\u{fffd}\u{fffd}".into())]
        );
        assert_eq!(keys_text(&p.advance(b"z")), "z");
    }

    #[test]
    fn osc_split_across_chunks_is_swallowed() {
        let mut p = Parser::new();
        assert_eq!(keys_text(&p.advance(b"a\x1b]11;rgb:1e1e/")), "a");
        assert_eq!(keys_text(&p.advance(b"1e1e/1e1e\x1b\\b")), "b");
    }

    #[test]
    fn alt_char_uses_escape_prefix() {
        let mut p = Parser::new();
        assert!(p.advance(b"\x1bd").into_iter().any(|ev| matches!(
            ev,
            Event::Key(KeyEvent {
                code: KeyCode::Char('d'),
                modifiers,
                ..
            }) if modifiers.contains(KeyModifiers::ALT)
        )));
    }

    #[cfg(unix)]
    #[test]
    fn complete_input_is_delivered_before_writer_eof_closes_the_stream() {
        let _lock = terminal_reader_test_lock();
        let (mut input, _replies, mut writer, fds) = pipe_terminal_input();
        writer.write_all(b"x").unwrap();
        drop(writer);

        assert!(matches!(
            recv_with_timeout(&mut input),
            Some(Event::Key(KeyEvent {
                code: KeyCode::Char('x'),
                ..
            }))
        ));
        assert_eq!(recv_with_timeout(&mut input), None);

        drop(input);
        for fd in fds {
            assert_fd_closed(fd);
        }
    }

    #[cfg(unix)]
    #[test]
    fn partial_escape_sequence_is_discarded_when_the_writer_closes() {
        let _lock = terminal_reader_test_lock();
        let (mut input, _replies, mut writer, fds) = pipe_terminal_input();
        writer.write_all(b"\x1b[").unwrap();
        drop(writer);

        assert_eq!(recv_with_timeout(&mut input), None);
        drop(input);
        for fd in fds {
            assert_fd_closed(fd);
        }
    }

    #[cfg(unix)]
    #[test]
    fn paused_reader_leaves_all_editor_bytes_on_the_input_fd() {
        let _lock = terminal_reader_test_lock();
        let (mut input, _replies, mut writer, fds) = pipe_terminal_input();
        let flags = unsafe { libc::fcntl(fds[0], libc::F_GETFL) };
        assert!(flags >= 0);
        assert_eq!(
            unsafe { libc::fcntl(fds[0], libc::F_SETFL, flags | libc::O_NONBLOCK) },
            0
        );
        let control = input.pause_handle();
        for _ in 0..8 {
            let paused = control.pause().unwrap();
            writer.write_all(b"editor input").unwrap();
            let mut bytes = [0u8; 12];
            assert_eq!(
                unsafe { libc::read(fds[0], bytes.as_mut_ptr().cast(), bytes.len()) },
                12
            );
            assert_eq!(&bytes, b"editor input");
            assert!(input.try_recv().is_err());
            drop(paused);
            writer.write_all(b"z").unwrap();
            assert_eq!(keys_text(&[recv_with_timeout(&mut input).unwrap()]), "z");
        }
        drop(control);
        drop(input);
        for fd in fds {
            assert_fd_closed(fd);
        }
    }

    #[cfg(unix)]
    #[test]
    fn paused_reader_resumes_during_unwind() {
        let _lock = terminal_reader_test_lock();
        let (mut input, _replies, mut writer, _) = pipe_terminal_input();
        let control = input.pause_handle();
        let panic = std::panic::catch_unwind(|| {
            let _paused = control.pause().unwrap();
            panic!("editor panic");
        });
        assert!(panic.is_err());
        writer.write_all(b"z").unwrap();
        assert_eq!(keys_text(&[recv_with_timeout(&mut input).unwrap()]), "z");
    }

    #[cfg(unix)]
    #[test]
    fn shutdown_interrupts_a_paused_reader() {
        let _lock = terminal_reader_test_lock();
        let (input, _replies, _writer, fds) = pipe_terminal_input();
        let control = input.pause_handle();
        let paused = control.pause().unwrap();
        drop(input);
        assert!(control.pause().is_err());
        drop(paused);
        drop(control);
        for fd in fds {
            assert_fd_closed(fd);
        }
    }

    #[cfg(unix)]
    #[test]
    fn shutdown_interrupts_a_blocked_reader_and_joins_it() {
        let _lock = terminal_reader_test_lock();
        let (input, _replies, writer, fds) = pipe_terminal_input();

        let started = std::time::Instant::now();
        drop(input);
        assert!(started.elapsed() < Duration::from_secs(1));
        for fd in fds {
            assert_fd_closed(fd);
        }
        drop(writer);
    }

    #[cfg(unix)]
    #[test]
    fn shutdown_interrupts_a_reader_with_buffered_escape_bytes() {
        let _lock = terminal_reader_test_lock();
        let (input, _replies, mut writer, fds) = pipe_terminal_input();
        writer.write_all(b"\x1b[").unwrap();
        wait_until_pipe_consumed(fds[0]);

        let started = std::time::Instant::now();
        drop(input);
        assert!(started.elapsed() < Duration::from_secs(1));
        for fd in fds {
            assert_fd_closed(fd);
        }
        drop(writer);
    }

    #[cfg(unix)]
    #[test]
    fn malformed_bytes_do_not_poison_following_input() {
        let _lock = terminal_reader_test_lock();
        let (mut input, _replies, mut writer, fds) = pipe_terminal_input();
        writer.write_all(&[0xff, 0xfe, b'z']).unwrap();

        assert!(matches!(
            recv_with_timeout(&mut input),
            Some(Event::Key(KeyEvent {
                code: KeyCode::Char('z'),
                ..
            }))
        ));

        drop(input);
        drop(writer);
        for fd in fds {
            assert_fd_closed(fd);
        }
    }

    #[cfg(unix)]
    #[test]
    fn repeated_spawn_and_drop_closes_input_and_shutdown_descriptors() {
        let _lock = terminal_reader_test_lock();
        for _ in 0..32 {
            let (input, _replies, writer, fds) = pipe_terminal_input();
            drop(input);
            for fd in fds {
                assert_fd_closed(fd);
            }
            drop(writer);
        }
    }
}
