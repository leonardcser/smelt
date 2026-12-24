//! The window that shows the session. A session starts in one or in the
//! background, can move to another, and works the same without any.

use std::io;
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use smelt_control::terminal_command::{Finished, TerminalCommand};
#[cfg(unix)]
use smelt_control::window::{FromSession, FromWindow};

use smelt_harness::session_host::{operations::ExitIntent, SessionFrontend};

use super::TuiApp;
#[cfg(unix)]
use crate::window::Held;
use crate::window::{Attachment, AttachmentEvent, Window};

/// How a session starts and what its window means to it.
#[derive(Default)]
pub struct WindowOptions {
    /// `None` starts the session in the background.
    pub window: Option<Window>,
    /// Keep the session running without a window, even when it has nothing to
    /// do.
    pub background: bool,
    /// End the session after this long without a window and without work.
    pub idle_exit: Option<Duration>,
    /// Lets the session tell its terminal how to reopen it.
    pub resume_token: Option<String>,
    /// Takes what the session prints to stderr while it runs.
    pub logs: PathBuf,
    /// Set off what the session prints when it ends from what is above it.
    pub blank_line: bool,
}

/// Where the session draws.
struct Screen {
    /// `None` in tests, which read the frames themselves.
    attachment: Option<Attachment>,
    focused: bool,
}

pub(crate) struct Windows {
    screen: Option<Screen>,
    /// The process that holds the terminal. It stays after the session gave
    /// the terminal back, until it hears how the session went on.
    #[cfg(unix)]
    held: Option<Held>,
    /// Windows that ask to show the running session.
    #[cfg(unix)]
    joining: (
        tokio::sync::mpsc::UnboundedSender<Window>,
        tokio::sync::mpsc::UnboundedReceiver<Window>,
    ),
    background: bool,
    idle_exit: Option<Duration>,
    idle_since: Option<Instant>,
    resume_token: Option<String>,
    logs: PathBuf,
    /// Of the last window.
    colors: Option<smelt_term::TerminalColors>,
    /// Shown again by the next window.
    title: Option<String>,
    /// Said to the window at the next pass of the loop, which leaves it.
    #[cfg(unix)]
    farewell: Option<FromSession>,
}

impl Default for Windows {
    fn default() -> Self {
        Self {
            screen: None,
            #[cfg(unix)]
            held: None,
            #[cfg(unix)]
            joining: tokio::sync::mpsc::unbounded_channel(),
            background: false,
            idle_exit: None,
            idle_since: None,
            resume_token: None,
            logs: PathBuf::new(),
            colors: None,
            title: None,
            #[cfg(unix)]
            farewell: None,
        }
    }
}

impl Screen {
    fn attachment(&mut self) -> Option<&mut Attachment> {
        self.attachment.as_mut()
    }
}

/// What the window that shows the session tells it.
pub(super) enum WindowEvent {
    Terminal(AttachmentEvent),
    #[cfg(unix)]
    Resized,
    #[cfg(unix)]
    Terminate,
    #[cfg(unix)]
    Joined(Window),
}

/// How long a session that lost its window stays once it has nothing left to
/// do, so that what follows the end of a turn still starts.
const LEFT_BEHIND: Duration = Duration::from_secs(1);

impl Windows {
    /// A screen without a terminal.
    #[cfg(any(test, feature = "harness"))]
    pub(super) fn for_tests() -> Self {
        Self {
            screen: Some(Screen {
                attachment: None,
                focused: true,
            }),
            ..Self::default()
        }
    }

    pub(super) async fn next(&mut self) -> WindowEvent {
        let terminal = async {
            match self.screen.as_mut().and_then(Screen::attachment) {
                Some(attachment) => attachment.next().await,
                None => std::future::pending().await,
            }
        };
        #[cfg(unix)]
        {
            let told = async {
                loop {
                    match &mut self.held {
                        Some(held) => match held.receive().await {
                            Some(FromWindow::Resized) => break WindowEvent::Resized,
                            Some(FromWindow::Closed) | None => {
                                break WindowEvent::Terminal(AttachmentEvent::Closed)
                            }
                            Some(FromWindow::Terminate) => break WindowEvent::Terminate,
                            Some(FromWindow::Ran { .. }) => {}
                        },
                        None => std::future::pending().await,
                    }
                }
            };
            tokio::select! {
                biased;
                event = terminal => WindowEvent::Terminal(event),
                event = told => event,
                Some(window) = self.joining.1.recv() => WindowEvent::Joined(window),
            }
        }
        #[cfg(not(unix))]
        WindowEvent::Terminal(terminal.await)
    }

    pub(super) fn current(&mut self) -> Option<&mut Attachment> {
        self.screen.as_mut()?.attachment()
    }

    /// The process that holds the terminal.
    pub(super) fn holder(&self) -> Option<u32> {
        #[cfg(unix)]
        return self.held.as_ref().map(Held::pid);
        #[cfg(not(unix))]
        self.screen.as_ref().map(|_| std::process::id())
    }

    /// Whether the terminal has focus, if there is one.
    pub(super) fn focus(&self) -> Option<bool> {
        self.screen.as_ref().map(|screen| screen.focused)
    }

    /// Whether anything looks at the frames.
    pub(super) fn visible(&self) -> bool {
        self.screen.is_some()
    }

    pub(super) fn focused(&self) -> bool {
        self.focus() == Some(true)
    }

    pub(super) fn background(&self) -> bool {
        self.background
    }

    /// Where windows that join go.
    #[cfg(unix)]
    pub(super) fn joining(&self) -> tokio::sync::mpsc::UnboundedSender<Window> {
        self.joining.0.clone()
    }

    fn write(&mut self, bytes: &[u8]) -> io::Result<bool> {
        let Some(attachment) = self.current() else {
            return Ok(false);
        };
        attachment.terminal().write_control_sequence(bytes)?;
        Ok(true)
    }

    fn set_title(&mut self, sequence: Option<String>) -> io::Result<bool> {
        let shown = match self.current() {
            Some(attachment) => {
                attachment.terminal().set_title(sequence.as_deref())?;
                true
            }
            None => false,
        };
        self.title = sequence;
        Ok(shown)
    }

    /// Run `command` in the terminal, over whatever is on it, or on a clear
    /// screen.
    fn run(&mut self, command: TerminalCommand, clear: bool) -> io::Result<Finished> {
        let Some(attachment) = self.screen.as_mut().and_then(Screen::attachment) else {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "unavailable without an attached terminal",
            ));
        };
        #[cfg(unix)]
        let held = &mut self.held;
        attachment.suspend(|| {
            if clear {
                // The alternate screen stays, so the user's scrollback never
                // flashes before an editor the command opens.
                use std::io::Write;
                let mut terminal = smelt_term::Output;
                terminal.write_all(b"\x1b[H\x1b[2J")?;
                terminal.flush()?;
            }
            #[cfg(unix)]
            match held {
                Some(held) => held.run(command),
                None => Err(io::ErrorKind::NotConnected.into()),
            }
            #[cfg(not(unix))]
            command.run()
        })
    }
}

/// The window that a session leaves to the process that takes over from it.
#[cfg(unix)]
pub struct KeptWindow {
    pub link: UnixStream,
    pub pid: u32,
    pub resume_token: Option<String>,
}

impl TuiApp {
    pub(super) async fn open_window(&mut self, options: WindowOptions) -> io::Result<()> {
        let agent_session = self.agent_session();
        self.windows.background = options.background;
        self.windows.idle_exit = options.idle_exit;
        self.windows.resume_token = options.resume_token.filter(|_| agent_session);
        self.windows.logs = options.logs;
        match options.window {
            Some(window) => match self.show_in(window, options.blank_line).await {
                #[cfg(unix)]
                Err(error) if self.windows.background => {
                    self.give_up_window(error).await;
                    Ok(())
                }
                shown => shown,
            },
            None => {
                self.set_terminal_focus(false);
                Ok(())
            }
        }
    }

    /// Draw in `window` from now on.
    async fn show_in(&mut self, window: Window, blank_line: bool) -> io::Result<()> {
        #[cfg(unix)]
        let pid = {
            if let Some(terminal) = window.terminal {
                crate::window::use_stdio(&terminal.stdio)?;
                let mut env: std::collections::HashMap<_, _> = terminal.env.into_iter().collect();
                self.windows.resume_token = env.remove(crate::program_resume::TOKEN_ENV);
                smelt_term::env::attach(
                    env.into_iter()
                        .map(|(name, value)| (name.into(), value.into())),
                );
            }
            self.windows.held = Some(Held::new(window.pid, window.link)?);
            // Before the terminal changes, so the window restores it if this
            // process dies.
            self.tell_window(&FromSession::Ready);
            self.tell_window_cwd();
            window.pid
        };
        #[cfg(not(unix))]
        let (Window, pid) = (window, std::process::id());
        if blank_line {
            println!();
        }
        let mut attachment = Attachment::claim(
            self.core.recent.state_root(),
            &self.windows.logs,
            pid,
            self.windows.resume_token.clone(),
        )
        .await?;
        if let Some(title) = &self.windows.title {
            attachment.terminal().set_title(Some(title))?;
        }
        let colors = *attachment.colors.colors();
        self.windows.colors = Some(colors);
        self.use_terminal_colors(&colors);
        self.windows.screen = Some(Screen {
            attachment: Some(attachment),
            focused: true,
        });
        if let Ok((width, height)) = smelt_term::size() {
            if (width, height) != (self.last_width, self.last_height) {
                self.handle_resize(width, height);
            }
        }
        self.set_terminal_focus(true);
        self.ui.force_redraw();
        self.request_urgent_render();
        Ok(())
    }

    /// Stop drawing and give the terminal back.
    pub(super) async fn release_terminal(&mut self) {
        let screen = self.windows.screen.take();
        let released = match screen.and_then(|screen| screen.attachment) {
            Some(attachment) => attachment.release().await,
            None => true,
        };
        #[cfg(unix)]
        if released {
            self.tell_window(&FromSession::Released);
        } else {
            // The terminal takes nothing, so nothing that is still printed may
            // wait for it either.
            self.drop_stdio();
        }
        #[cfg(not(unix))]
        let _ = released;
    }

    #[cfg(unix)]
    fn drop_stdio(&self) {
        if let Err(error) = crate::window::drop_stdio(&self.windows.logs) {
            protocol::log::entry(
                protocol::log::Level::Warn,
                "window_release_failed",
                &serde_json::json!({ "error": error.to_string() }),
            );
        }
    }

    /// Whether the terminal takes output. One that stalled takes nothing until
    /// it goes on, and then needs a whole frame.
    pub(super) fn terminal_takes_output(&mut self) -> bool {
        if !smelt_term::output::stalled() {
            return true;
        }
        let resumed = smelt_term::output::resume();
        if resumed {
            self.ui.force_redraw();
        }
        resumed
    }

    /// Returns whether the session ends.
    pub(super) async fn handle_window_event(&mut self, event: WindowEvent) -> bool {
        match event {
            WindowEvent::Terminal(AttachmentEvent::Input(event)) => {
                return self.handle_input(event);
            }
            WindowEvent::Terminal(AttachmentEvent::Reply(reply)) => {
                #[cfg(unix)]
                self.handle_terminal_reply(reply);
                #[cfg(not(unix))]
                let _ = reply;
            }
            #[cfg(unix)]
            WindowEvent::Resized => self.resize_to_terminal(),
            WindowEvent::Terminal(AttachmentEvent::Closed) => {
                self.lose_window().await;
            }
            #[cfg(unix)]
            WindowEvent::Terminate => self.terminate(),
            #[cfg(unix)]
            WindowEvent::Joined(window) => self.join_window(window).await,
        }
        false
    }

    /// The terminal closed. The session goes on while it has something to do.
    async fn lose_window(&mut self) {
        #[cfg(unix)]
        if self.windows.background || self.works_alone() {
            self.detach_window(String::new()).await;
            return;
        }
        self.terminate();
    }

    /// Whether the agent works, or will go on, without the user.
    fn works_alone(&self) -> bool {
        self.agent_session() && self.agent_status() == "working"
    }

    #[cfg(unix)]
    fn resize_to_terminal(&mut self) {
        if let Some(attachment) = self.windows.current() {
            attachment.resized();
        }
        if let Ok((width, height)) = smelt_term::size() {
            if width != self.last_width || height != self.last_height {
                self.handle_resize(width, height);
            }
            self.render_normal();
        }
    }

    /// Batches frames, not input: each wheel tick has its own target and
    /// modifiers.
    fn handle_input(&mut self, event: crossterm::event::Event) -> bool {
        let mut needs_frame = self.event_needs_frame(&event);
        let started_at = self.core.clock.instant_now();
        if self.dispatch_terminal_event(event) {
            return true;
        }
        for _ in 1..super::READY_QUEUE_DRAIN_MAX_ITEMS_PER_FRAME {
            let now = self.core.clock.instant_now();
            if now.saturating_duration_since(started_at) >= super::READY_QUEUE_DRAIN_MAX_DURATION {
                break;
            }
            let Some(event) = self.windows.current().and_then(Attachment::try_input) else {
                break;
            };
            needs_frame |= self.event_needs_frame(&event);
            if self.dispatch_batched_terminal_event(event, &mut smelt_term::Output) {
                return true;
            }
        }
        if needs_frame {
            self.dispatch_ui_window_events(false);
            // The next dialog replaces an answered one in the same frame.
            self.open_deferred_dialogs();
            self.render_normal();
        }
        false
    }

    #[cfg(unix)]
    fn handle_terminal_reply(&mut self, reply: crate::term_input::TerminalReply) {
        use crate::term_input::TerminalReply;
        let Some(attachment) = self.windows.current() else {
            return;
        };
        match reply {
            TerminalReply::KittyGraphics(layers) => {
                if attachment.graphics_answered(layers, false) {
                    self.ui.force_redraw();
                }
            }
            TerminalReply::TmuxGraphics { layers, attached } => {
                if attachment.graphics_answered(layers, attached) {
                    self.ui.force_redraw();
                }
            }
            TerminalReply::CellPixels(pixels) => {
                smelt_view::display_layout::set_kitty_cell_pixels(Some(pixels));
            }
            TerminalReply::Colors(colors) => {
                if attachment.colors.answered(*colors) {
                    let colors = *attachment.colors.colors();
                    self.windows.colors = Some(colors);
                    self.use_terminal_colors(&colors);
                    // The configuration builds on them.
                    if self.agent_session() {
                        self.schedule_lua_config_reload();
                    }
                }
            }
        }
        smelt_view::display_layout::remember_kitty_detection(self.core.recent.state_root());
        self.request_urgent_render();
    }

    /// Tell the terminal the command that reopens this session.
    pub(super) fn sync_program_resume(&mut self) {
        // Only a quit forgets the session. A terminal that restarts after a
        // signal should still reopen it, and a restart reports it again.
        let quits = self.exit.is_some() && self.exit_kind() == super::exit::ExitKind::Quit;
        let target = self
            .conversation
            .resume_argv()
            .filter(|_| !quits)
            .map(|argv| (argv, self.conversation.session().cwd.clone()));
        if let Some(attachment) = self.windows.current() {
            attachment.sync_program_resume(target);
        }
    }

    /// How long until the session has gone unused for too long, or `None`
    /// while something uses it. Ends a session that has.
    pub(super) fn idle_exit_delay(&mut self) -> Option<Duration> {
        let background = self.windows.background;
        let (limit, works) = if background {
            let works = self.prompt_input_is_busy() || self.continuation_is_scheduled();
            (self.windows.idle_exit?, works)
        } else {
            // Nobody is expected back to answer what it asks.
            (LEFT_BEHIND, self.works_alone())
        };
        if works || self.windows.visible() || self.windows.holder().is_some() {
            self.windows.idle_since = None;
            return None;
        }
        let now = self.core.clock.instant_now();
        let since = *self.windows.idle_since.get_or_insert(now);
        let left = (since + limit).saturating_duration_since(now);
        if left.is_zero() {
            self.windows.idle_since = None;
            if !background {
                self.terminate();
                return Some(Duration::ZERO);
            }
            // What the session still waits for keeps it for another while. A
            // session that cannot be saved would never end otherwise.
            if self.check_no_work().is_ok() && self.exit_for_control(ExitIntent::Stop).is_ok() {
                return Some(Duration::ZERO);
            }
            return Some(limit);
        }
        Some(left)
    }

    /// `command` runs in the terminal until it ends, then smelt repaints.
    pub(super) fn run_terminal_command(
        &mut self,
        command: TerminalCommand,
        clear: bool,
    ) -> io::Result<Finished> {
        let finished = self.windows.run(command, clear);
        // The command may overwrite the alternate screen; rebuild the render
        // baseline.
        self.ui.force_redraw();
        finished
    }

    pub(crate) fn write_terminal_control(&mut self, bytes: &[u8]) -> io::Result<bool> {
        self.windows.write(bytes)
    }

    /// `None` leaves the title to the terminal.
    pub(crate) fn set_terminal_title(&mut self, sequence: Option<String>) -> io::Result<bool> {
        self.windows.set_title(sequence)
    }

    pub(super) fn set_terminal_focus(&mut self, focused: bool) {
        if let Some(screen) = &mut self.windows.screen {
            screen.focused = focused;
        }
        self.ui.set_terminal_focus(focused);
        self.core
            .signals
            .publish_if_changed("terminal_focused", focused);
    }

    /// End a session that cannot do its work while nobody sees why. Its
    /// starter reads `reason`.
    pub(super) fn end_unseen(&mut self, reason: &str) {
        if !self.windows.visible() {
            self.request_quit(Some(super::QuitExit {
                code: 1,
                message: Some(format!("error: {reason}")),
            }));
        }
    }

    /// Leave the window, to `next` if that names a session, and keep this
    /// session running.
    pub(crate) fn request_detach(&mut self, next: Option<String>) -> Result<(), String> {
        #[cfg(unix)]
        {
            if !self.agent_session() {
                return Err("a Lua subcommand cannot run in the background".into());
            }
            if self.windows.held.is_none() {
                return Err("no window shows this session".into());
            }
            self.windows.farewell = Some(match next {
                Some(session) => self.switch_to(session),
                None => FromSession::Detached {
                    reason: self.detached_hint(),
                },
            });
            Ok(())
        }
        #[cfg(not(unix))]
        {
            let _ = next;
            Err("running a session in the background requires Unix".into())
        }
    }

    /// Show another session in the window. This one keeps running only in the
    /// background.
    pub(crate) fn request_switch(&mut self, session: String) -> Result<(), String> {
        #[cfg(unix)]
        {
            if self.windows.background {
                return self.request_detach(Some(session));
            }
            if !self.agent_session() || self.windows.held.is_none() {
                return Err("no window shows this session".into());
            }
            self.request_exit_to(session);
            Ok(())
        }
        #[cfg(not(unix))]
        {
            let _ = session;
            Err("showing a running session requires Unix".into())
        }
    }
}

#[cfg(unix)]
impl TuiApp {
    fn detached_hint(&self) -> String {
        let id = self.conversation.session().id.clone();
        let resume = smelt_tools::process::shell_join(&["smelt".into(), "--resume".into(), id]);
        format!(
            "detached; the session keeps running. attach with:\n{}\n",
            resume.unwrap_or_default()
        )
    }

    fn switch_to(&self, session: String) -> FromSession {
        FromSession::Switch {
            session,
            args: self.lua.config_args(),
        }
    }

    /// Leave the window if the user asked for that.
    pub(super) async fn serve_farewell(&mut self) {
        if let Some(farewell) = self.windows.farewell.take() {
            self.windows.background = true;
            self.leave_window(farewell).await;
        }
    }

    async fn join_window(&mut self, window: Window) {
        if !window.is_open() {
            return;
        }
        self.detach_window("another window took over the session\n".into())
            .await;
        let before = self.windows.colors;
        if let Err(error) = self.show_in(window, true).await {
            self.give_up_window(error).await;
            return;
        }
        if self.windows.colors != before {
            // The configuration builds on the terminal's colors.
            self.schedule_lua_config_reload();
        }
    }

    async fn detach_window(&mut self, reason: String) {
        self.leave_window(FromSession::Detached { reason }).await;
    }

    async fn give_up_window(&mut self, error: io::Error) {
        self.detach_window(format!("cannot use this terminal: {error}\n"))
            .await;
    }

    /// Give the terminal back and go on without it.
    async fn leave_window(&mut self, farewell: FromSession) {
        self.release_terminal().await;
        let Some(held) = self.windows.held.take() else {
            return;
        };
        held.send(&farewell);
        self.drop_stdio();
        self.set_terminal_focus(false);
        self.ui.cancel_pointer_interaction();
    }

    pub(super) fn tell_window_cwd(&self) {
        self.tell_window(&FromSession::Moved {
            cwd: self.workspace.cwd().into(),
        });
    }

    fn tell_window(&self, message: &FromSession) {
        if let Some(held) = &self.windows.held {
            held.send(message);
        }
    }

    /// Tell the window that the session ended, once nothing more is printed.
    pub fn close_window(&self, code: i32) {
        self.tell_window(&match self.exit_to() {
            Some(session) => self.switch_to(session.to_owned()),
            None => FromSession::Ended { code },
        });
    }

    /// The window for the process that takes over from this one.
    pub fn keep_window(&mut self) -> Option<KeptWindow> {
        let (link, pid) = self.windows.held.take()?.into_parts();
        Some(KeptWindow {
            link,
            pid,
            resume_token: self.windows.resume_token.clone(),
        })
    }
}
