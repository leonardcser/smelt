//! The terminal that this app draws in.

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::PathBuf;

use smelt_lifecycle::exit::ExitKind;

use super::TuiApp;
use super::Viewer;
use crate::terminal_command::{Finished, TerminalCommand};
use crate::window::{Attachment, AttachmentEvent};

/// How the app uses the terminal of its process.
#[derive(Default)]
pub struct ScreenOptions {
    /// Lets the app tell its terminal how to reopen the session.
    pub resume_token: Option<String>,
    /// Set off what smelt prints when it ends from what is above it.
    pub blank_line: bool,
}

struct Shown {
    /// `None` in tests, which read the frames themselves.
    attachment: Option<Attachment>,
    focused: bool,
}

#[derive(Default)]
pub(crate) struct Screen {
    shown: Option<Shown>,
    /// Takes what the process prints to stderr while it runs.
    pub(super) logs: PathBuf,
}

impl Screen {
    /// A screen without a terminal.
    #[cfg(any(test, feature = "harness"))]
    pub(super) fn for_tests() -> Self {
        Self {
            shown: Some(Shown {
                attachment: None,
                focused: true,
            }),
            ..Self::default()
        }
    }

    pub(super) async fn next(&mut self) -> AttachmentEvent {
        match self.current() {
            Some(attachment) => attachment.next().await,
            None => std::future::pending().await,
        }
    }

    pub(super) fn current(&mut self) -> Option<&mut Attachment> {
        self.shown.as_mut()?.attachment.as_mut()
    }

    /// Whether the terminal has focus, if there is one.
    pub(super) fn focus(&self) -> Option<bool> {
        self.shown.as_ref().map(|shown| shown.focused)
    }

    /// Whether anything looks at the frames.
    pub(super) fn visible(&self) -> bool {
        self.shown.is_some()
    }

    pub(super) fn focused(&self) -> bool {
        self.focus() == Some(true)
    }

    /// Run `command` in the terminal, over whatever is on it, or on a clear
    /// screen.
    fn run(&mut self, command: &TerminalCommand, clear: bool) -> io::Result<Finished> {
        let Some(attachment) = self.current() else {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "unavailable without a terminal",
            ));
        };
        attachment.suspend(|| {
            if clear {
                // The alternate screen stays, so the user's scrollback never
                // flashes before an editor the command opens.
                use std::io::Write;
                let mut terminal = smelt_term::Output;
                terminal.write_all(b"\x1b[H\x1b[2J")?;
                terminal.flush()?;
            }
            command.run()
        })
    }
}

impl TuiApp {
    pub(super) async fn open_screen(&mut self, options: ScreenOptions) -> io::Result<()> {
        if options.blank_line {
            println!();
        }
        let attachment = Attachment::claim(
            self.core.recent.state_root(),
            &self.screen.logs,
            options.resume_token.filter(|_| self.shows_session()),
        )
        .await?;
        let colors = *attachment.colors();
        self.use_terminal_colors(&colors);
        self.screen.shown = Some(Shown {
            attachment: Some(attachment),
            focused: false,
        });
        self.wheel_latch.enter(self.core.clock.instant_now());
        self.follow_terminal_size();
        // A preview hears from its terminal when the user comes to it.
        self.set_terminal_focus(!self.previews());
        self.request_urgent_render();
        Ok(())
    }

    /// Stop drawing and give the terminal back.
    pub(super) async fn release_terminal(&mut self) {
        let attachment = self.screen.shown.take().and_then(|shown| shown.attachment);
        let Some(attachment) = attachment else { return };
        if attachment.release().await {
            return;
        }
        // The terminal takes nothing, so nothing that is still printed may wait
        // for it either.
        #[cfg(unix)]
        if let Err(error) = crate::window::drop_stdio(&self.screen.logs) {
            protocol::log::entry(
                protocol::log::Level::Warn,
                "terminal_release_failed",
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

    /// Returns whether the app ends.
    pub(super) fn handle_screen_event(&mut self, event: AttachmentEvent) -> bool {
        match event {
            AttachmentEvent::Input(event) => return self.handle_input(event),
            AttachmentEvent::Reply(reply) => {
                #[cfg(unix)]
                self.handle_terminal_reply(reply);
                #[cfg(not(unix))]
                let _ = reply;
            }
            AttachmentEvent::Closed => self.exit_as(ExitKind::Closed),
        }
        false
    }

    #[cfg(unix)]
    pub(super) fn handle_terminal_resized(&mut self) {
        if let Some(attachment) = self.screen.current() {
            attachment.resized();
            self.follow_terminal_size();
            self.render_normal();
        }
    }

    /// Draws the next frame in full, even at the size from before: the terminal
    /// can have dropped cells at a size in between, and waits for a frame of
    /// this one.
    fn follow_terminal_size(&mut self) {
        if let Ok((width, height)) = smelt_term::size() {
            if (width, height) != (self.last_width, self.last_height) {
                self.handle_resize(width, height);
            }
        }
        self.ui.force_redraw();
    }

    /// Batches frames, not input: each wheel tick has its own target and
    /// modifiers.
    fn handle_input(&mut self, event: crossterm::event::Event) -> bool {
        let mut needs_frame = self.event_needs_frame(&event);
        let started_at = self.core.clock.instant_now();
        if self.dispatch_terminal_event(event) {
            return true;
        }
        for _ in 1..super::READY_QUEUE_DRAIN_MAX_ITEMS {
            let now = self.core.clock.instant_now();
            if now.saturating_duration_since(started_at) >= super::READY_QUEUE_DRAIN_MAX_DURATION {
                break;
            }
            let Some(event) = self.screen.current().and_then(Attachment::try_input) else {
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
        use smelt_lifecycle::Configured;
        let Some(attachment) = self.screen.current() else {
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
                smelt_term::kitty::set_cell_pixels(Some(pixels));
            }
            TerminalReply::Colors(colors) => {
                if attachment.reported(*colors) {
                    let colors = *attachment.colors();
                    self.use_terminal_colors(&colors);
                    // The configuration builds on them.
                    if self.shows_session() {
                        self.schedule_config_reload();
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
        let quits = self.exit.is_some() && self.exit_kind() == ExitKind::Quit;
        let target = self
            .resume_argv()
            .filter(|_| !quits)
            .map(|argv| (argv, self.viewer().and_then(Viewer::cwd).map(str::to_owned)));
        if let Some(attachment) = self.screen.current() {
            attachment.sync_program_resume(target);
        }
    }

    /// `command` runs in the terminal until it ends, then smelt repaints.
    pub(super) fn run_terminal_command(
        &mut self,
        command: TerminalCommand,
        clear: bool,
    ) -> io::Result<Finished> {
        let finished = tokio::task::block_in_place(|| self.screen.run(&command, clear));
        // The command may overwrite the alternate screen; rebuild the render
        // baseline.
        self.ui.force_redraw();
        finished
    }

    pub(crate) fn open_file_in_editor(
        &mut self,
        path: &str,
        line: Option<u32>,
    ) -> Result<(), String> {
        let path = self.core.env.cwd().join(path);
        if !path.is_file() {
            return Err(format!("editor: not a file: {}", path.display()));
        }
        let (program, mut args) = crate::input::editor::editor_command_from_env()
            .map_err(|error| format!("editor: {error}"))?;
        args.extend(crate::input::editor::file_args(&program, path, line));
        match self.run_editor(&program, &args) {
            Ok(finished) if finished.success => Ok(()),
            Ok(finished) => Err(format!("editor exited with {}", finished.status)),
            Err(error) => Err(format!("editor: {error}")),
        }
    }

    /// Run an editor and return how it ended.
    pub(super) fn run_editor(
        &mut self,
        program: &OsStr,
        args: &[OsString],
    ) -> io::Result<Finished> {
        let argv = std::iter::once(program)
            .chain(args.iter().map(OsString::as_os_str))
            .map(|arg| {
                arg.to_str().map(str::to_owned).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("not UTF-8: {}", arg.to_string_lossy()),
                    )
                })
            })
            .collect::<Result<_, _>>()?;
        let command = TerminalCommand {
            argv,
            cwd: self.core.env.cwd(),
            keep_errors: false,
        };
        self.run_terminal_command(command, false)
    }

    /// Run `argv` on the terminal, relative to the session cwd. Its error
    /// output shows on the terminal as it comes and is kept, so a failure
    /// reads as the command's own message.
    pub(crate) fn run_in_terminal(
        &mut self,
        argv: Vec<String>,
        cwd: Option<&str>,
    ) -> Result<(), String> {
        let Some(program) = argv.first().cloned() else {
            return Err("terminal.run: empty command".into());
        };
        let command = TerminalCommand {
            argv,
            cwd: self.core.env.cwd().join(cwd.unwrap_or(".")),
            keep_errors: true,
        };
        let finished = self
            .run_terminal_command(command, true)
            .map_err(|error| format!("{program}: {error}"))?;
        if finished.success {
            Ok(())
        } else if finished.errors.is_empty() {
            Err(format!("{program} exited with {}", finished.status))
        } else {
            Err(finished.errors)
        }
    }

    /// Draw with the terminal's own palette, on its light or dark background.
    fn use_terminal_colors(&mut self, colors: &smelt_term::TerminalColors) {
        smelt_core::palette::set_terminal(colors.palette());
        if let Some(light) = colors.light {
            let theme = self.lua.shared().appearance().set_background(light);
            self.show_theme(theme);
        }
    }

    pub(crate) fn write_terminal_control(&mut self, bytes: &[u8]) -> io::Result<bool> {
        let Some(attachment) = self.screen.current() else {
            return Ok(false);
        };
        attachment.terminal().write_control_sequence(bytes)?;
        Ok(true)
    }

    /// `None` leaves the title to the terminal.
    pub(crate) fn set_terminal_title(&mut self, sequence: Option<String>) -> io::Result<bool> {
        let Some(attachment) = self.screen.current() else {
            return Ok(false);
        };
        attachment.terminal().set_title(sequence.as_deref())?;
        Ok(true)
    }

    pub(super) fn set_terminal_focus(&mut self, focused: bool) {
        if let Some(shown) = &mut self.screen.shown {
            shown.focused = focused;
        }
        self.ui.set_terminal_focus(focused);
        self.core
            .signals
            .publish_if_changed("terminal_focused", focused);
    }
}
