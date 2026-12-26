//! What the UI does for as long as its process runs.

use super::handoff::Handoff;
use super::{AppEvent, QueueStage, Role, ScreenOptions, TuiApp};
use crate::commands::CommandSource;
use smelt_core::lua::{BringUpKind, LuaBringUpError};
use smelt_core::part::Part;
use smelt_core::trust::TrustState;
use smelt_harness::lifecycle::exit::{ExitKind, ExitStatus};
use smelt_harness::lifecycle::Configured;
use std::path::PathBuf;
use std::time::Duration;

/// What [`TuiApp::run`] draws in, and what it starts with.
pub struct RunOptions {
    /// The use of this process's terminal.
    pub screen: ScreenOptions,
    /// Takes what the process prints to stderr while it runs.
    pub logs: PathBuf,
    /// Runs like something typed into the prompt.
    pub initial_message: Option<String>,
    pub handoff: Option<Handoff>,
}

impl TuiApp {
    pub async fn run(&mut self, options: RunOptions) {
        if let Err(error) = self.launch(options).await {
            let message = format!("smelt: cannot use the terminal: {error}");
            self.request_quit(Some(ExitStatus::failure(message)));
            self.release_terminal().await;
            return;
        }
        let mut before_first_frame = Some(smelt_perf::perf::begin("startup:pre_first_frame"));
        let mut animated = false;
        loop {
            self.quit_closed_command();
            if self.quit_is_pending() || self.dispatch_held_keys(&mut smelt_term::Output) {
                break;
            }
            let settled = self.settle();
            match before_first_frame.take() {
                Some(startup) => {
                    drop(startup);
                    self.render_first();
                }
                None if self.scheduled_frame_is_due() => self.render_scheduled(),
                None => {}
            }
            let animates = self.schedule_frames(animated);
            self.sync_program_resume();
            self.next_event(settled, animates).await;
            animated = animates;
        }
        self.end().await;
    }

    async fn launch(&mut self, options: RunOptions) -> std::io::Result<()> {
        smelt_view::display_layout::set_kitty_graphics_setting(
            smelt_view::display_layout::KittyGraphics::from_setting(
                &self.core.config.settings.kitty_graphics,
            ),
        );
        // Claims the terminal before Lua loads: a configured colorscheme goes
        // over the terminal's own colors, and title effects need a terminal.
        self.screen.logs = options.logs;
        self.open_screen(options.screen).await?;

        let lua_launch = smelt_perf::perf::begin("startup:lua_launch");
        let failure = self.launch_lua();
        if let Some(handoff) = options.handoff {
            self.take_over(handoff);
        }
        self.finish_launch(failure.as_ref());
        drop(lua_launch);

        // The session on this machine says so itself.
        let untrusted = matches!(self.lua.project_trust, TrustState::Untrusted { .. });
        if untrusted && !self.session_is_here() {
            self.notify("project .smelt/ content not trusted; run /trust to load it".into());
        }
        if let Some(message) = options.initial_message {
            self.submit_initial_message(message);
        }
        Ok(())
    }

    /// Fires the launched generation's `ready` event, once the state it may
    /// ask for is in place.
    pub(crate) fn finish_launch(&mut self, failure: Option<&LuaBringUpError>) {
        self.fire_ready(BringUpKind::Launch);
        let reason = failure.map(ToString::to_string);
        self.require_command_view(reason.as_deref());
    }

    /// Does all there is to do now. Returns whether more may follow at once.
    fn settle(&mut self) -> bool {
        self.tick_runtime();
        let changed = self.drain_idle_work();
        if changed {
            self.request_continuation_render();
        }
        self.open_deferred_dialogs();
        changed
    }

    /// What waits until no Lua runs: a reload, and a layout that Lua changed,
    /// so that keys before the next frame find their window. Returns whether
    /// there was anything.
    pub(crate) fn drain_idle_work(&mut self) -> bool {
        let mut changed = self.poll_lifecycle();
        if self.lua.shared().layout_refresh_pending() {
            self.refresh_main_layout();
            changed = true;
        }
        changed
    }

    pub(crate) fn tick_runtime(&mut self) {
        self.tick_timers();
        self.expire_pending_keymap_chord();
        self.publish_diff_signals();
        self.present_to_session();
        self.drain_signals_pending();
        self.drive_lua_tasks();
        self.pump_lua();
        self.dispatch_ui_window_events(true);
    }

    fn render_first(&mut self) {
        let first_render = smelt_perf::perf::begin("startup:first_render");
        self.render_normal();
        smelt_perf::perf::record_value(
            "startup:first_frame_at_us",
            smelt_perf::perf::timestamp_us(),
        );
        drop(first_render);
        // Reading the workspace and watching the config never leave the
        // screen blank.
        let files = &mut self.core.workspace_files;
        self.lua.shared().configure_file_search(files);
        let _ = files.warmup(self.lifecycle.workspace.cwd_path());
        self.start_auto_reload();
    }

    /// Asks for the frames that show what goes on. `animated` tells whether
    /// something was animated at the last pass. Returns whether it is now.
    fn schedule_frames(&mut self, animated: bool) -> bool {
        let interval = self.animation_frame_interval();
        if let Some(interval) = interval {
            self.request_animation_render(interval);
        } else if animated {
            // The last animated frame is stale once animation stops
            // (a flash, a closed overlay); paint the settled state.
            self.request_urgent_render();
        }
        let now = self.core.clock.instant_now();
        if let Some(delay) = self.scroll.next_delay(now) {
            self.request_animation_render(delay);
        }
        self.schedule_lua_frame();
        interval.is_some()
    }

    /// Waits for what happens next and handles it. `more` asks for another
    /// pass right after what waits already.
    async fn next_event(&mut self, more: bool, animates: bool) {
        let frame = self.scheduled_frame_delay();
        let wakeup = self.wakeup_delay();
        tokio::select! {
            biased;

            event = self.screen.next() => {
                if self.handle_screen_event(event) {
                    self.request_quit(None);
                }
            }

            Some(event) = self.events.recv() => {
                self.handle_event(event);
                self.request_continuation_render();
            }

            news = async {
                match &mut self.role {
                    Role::Viewer(viewer) => viewer.news().await,
                    Role::Command(_) => std::future::pending().await,
                }
            } => self.handle_news(news),

            Some(_) = self.lua.receive_wakeup() => {
                self.lua.take_wakeups();
                self.flush_lua_callbacks();
                self.drive_lua_tasks();
            }

            () = self.lifecycle.auto_reload.changed() => {
                self.schedule_config_reload();
            }

            () = after(frame) => {
                if animates && self.tick_drag_autoscroll_with_transcript_intent() {
                    self.dispatch_ui_window_events(false);
                    self.render_normal();
                } else {
                    self.render_scheduled();
                }
            }

            () = after(wakeup) => {
                self.tick_timers();
                self.drive_lua_tasks();
                let now = self.core.clock.instant_now();
                if self.transcript.next_refresh_at().is_some_and(|due| due <= now) {
                    self.request_continuation_render();
                }
            }

            // What is left goes on only after every event above had its turn.
            () = std::future::ready(()), if more => {}
        }
    }

    /// When a timer, a Lua task, a key chord, a held dialog or a transcript
    /// renderer is due next.
    fn wakeup_delay(&self) -> Option<Duration> {
        let now = self.core.clock.instant_now();
        let deadlines = self.core.timers.next_deadline();
        deadlines
            .into_iter()
            .chain(self.lua.next_task_wakeup(now))
            .chain(self.transcript.next_refresh_at())
            .map(|deadline| deadline.saturating_duration_since(now))
            .chain(self.pending_keymap_chord_expiry_delay())
            .chain(self.deferred_dialog_delay())
            .min()
    }

    pub(super) fn handle_event(&mut self, event: AppEvent) {
        match event {
            AppEvent::SessionPreviewRead(result) => self.handle_session_preview_read(result),
            AppEvent::Program { win, event } => self.handle_program_event(win, event),
            AppEvent::Terminate => self.exit_as(ExitKind::Terminated),
            AppEvent::TerminalClosed => self.exit_as(ExitKind::Closed),
            #[cfg(unix)]
            AppEvent::TerminalResized => self.handle_terminal_resized(),
        }
    }

    async fn end(&mut self) {
        self.sync_program_resume();
        self.prepare_restart();
        self.release_terminal().await;
        self.leave_session().await;
    }

    /// Ends Lua at process exit. Returns the errors of its handlers.
    pub fn shutdown_lua(&mut self) -> Vec<String> {
        self.end_lua(self.exit_kind().reason())
    }

    /// Runs the message of the command line, as in `smelt "fix the bug"`.
    fn submit_initial_message(&mut self, message: String) {
        match self.lua.startup_command(&message) {
            Ok(Some(line)) => {
                self.run_command_line(line, CommandSource::Prompt(QueueStage::Turn));
            }
            Ok(None) => self.run_in_session(message, QueueStage::Turn),
            Err(error) => self.notify_error(error),
        }
    }

    /// A Lua subcommand's view is its only UI, so its launch `ready`
    /// handlers must open a modal one. Without one, quit with an error that
    /// names `failure`, why Lua failed to launch, if it did.
    fn require_command_view(&mut self, failure: Option<&str>) {
        let Role::Command(command) = &self.role else {
            return;
        };
        if self.quit_is_pending() || self.ui.active_modal().is_some() {
            return;
        }
        let reason = failure.unwrap_or("no view opened");
        let message = format!("smelt {}: {reason}", command.name);
        self.request_quit(Some(ExitStatus::failure(message)));
    }

    /// Once a Lua subcommand's view closes, quit: it was the only UI. The
    /// main loop checks before it waits for the next event, so the event
    /// that closed the view ends the run.
    pub(crate) fn quit_closed_command(&mut self) {
        if self.command_without_view() {
            self.request_quit(None);
        }
    }

    /// Whether a Lua subcommand runs and no view of it shows: before its
    /// view opens, or after it closes.
    pub(crate) fn command_without_view(&self) -> bool {
        !self.shows_session() && self.ui.active_modal().is_none()
    }
}

/// Waits for `delay`, or forever without one.
async fn after(delay: Option<Duration>) {
    match delay {
        Some(delay) => tokio::time::sleep(delay).await,
        None => std::future::pending().await,
    }
}
