use super::*;

/// One unit of input to the app: what the main loop would take from the
/// terminal, the engine, Lua, a shell command or the clock.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum SourceEvent {
    /// Raw terminal event (key, mouse, paste, focus, resize).
    Term(Event),
    /// Event emitted by the engine task (turn lifecycle, tool calls, etc).
    Engine { event: Box<EngineEvent> },
    /// A Lua-side task pushed work onto the inbox; the loop should
    /// drain pending callbacks and resume parked coroutines.
    LuaWakeup,
    /// Output from a foregrounded shell-exec child process.
    ExecOutput(String),
    /// A foregrounded shell-exec child process exited with this code.
    ExecDone(Option<i32>),
    /// Advance the virtual clock by `ms` milliseconds.
    Tick(u64),
    /// Terminal window resize (SIGWINCH on Unix). Carries the new
    /// dimensions in cells.
    Resize { width: u16, height: u16 },
}

impl SourceEvent {
    pub fn engine(event: EngineEvent) -> Self {
        Self::Engine {
            event: Box::new(event),
        }
    }
}

/// A key press, to feed alone or in a batch.
pub fn key_press(code: KeyCode, modifiers: KeyModifiers) -> Event {
    Event::Key(KeyEvent {
        code,
        modifiers,
        kind: KeyEventKind::Press,
        state: KeyEventState::NONE,
    })
}

impl TestApp {
    /// Feed a single event. Drains any engine commands the dispatch
    /// produced into the action log. Captures the per-thread allocation
    /// delta for this event into [`Self::last_alloc_delta`].
    pub fn feed_one(&mut self, ev: SourceEvent) {
        let (a0, b0) = smelt_perf::alloc::thread_snapshot();
        self.sync();
        {
            match ev {
                SourceEvent::Term(ev) => {
                    let needs_frame = self.tui.event_needs_frame(&ev);
                    self.dispatch_term(ev);
                    // The render loop reports window events before it paints
                    // the batch, here a batch of one event.
                    if needs_frame {
                        self.tui.deliver_window_events();
                        self.tui.open_deferred_dialogs();
                    }
                }
                SourceEvent::Engine { event } => {
                    self.session.dispatch_engine_event(*event);
                }
                SourceEvent::Tick(ms) => {
                    self.clock.advance(Duration::from_millis(ms));
                }
                SourceEvent::LuaWakeup => {
                    for part in self.parts() {
                        part.flush_lua_callbacks();
                        part.drive_lua_tasks();
                    }
                }
                SourceEvent::ExecOutput(line) => {
                    self.session.conversation.append_exec_output(line);
                }
                SourceEvent::ExecDone(_) => {
                    self.session.conversation.finish_exec(None);
                }
                SourceEvent::Resize { width, height } => {
                    self.tui.handle_resize(width, height);
                }
            }
            for part in self.parts() {
                part.pump_lua();
                part.drain_idle_work();
                part.drain_signals_pending();
            }
        }
        self.drain_cmd();
        let (a1, b1) = smelt_perf::alloc::thread_snapshot();
        self.last_alloc = Some(AllocDelta {
            allocs: a1.saturating_sub(a0),
            bytes_grown: b1.saturating_sub(b0),
        });
    }

    /// Feed a single event and panic if the per-event allocation delta
    /// exceeds `budget`. Useful as a regression guard against accidental
    /// per-keystroke growth and as a hard cap for external scenario drivers.
    pub fn feed_one_within_budget(&mut self, ev: SourceEvent, budget: AllocBudget) {
        self.feed_one(ev);
        let delta = self.last_alloc.expect("feed_one populates last_alloc");
        assert!(
            delta.allocs <= budget.max_allocs,
            "event exceeded alloc-count budget: {} > {} ({} bytes grown)",
            delta.allocs,
            budget.max_allocs,
            delta.bytes_grown
        );
        assert!(
            delta.bytes_grown <= budget.max_bytes,
            "event exceeded bytes-grown budget: {} > {} ({} allocs)",
            delta.bytes_grown,
            budget.max_bytes,
            delta.allocs
        );
    }

    /// Allocation delta captured by the most recent [`Self::feed_one`].
    pub(crate) fn last_alloc_delta(&self) -> Option<AllocDelta> {
        self.last_alloc
    }

    /// Render one frame to real stdout. Drives the same compositor
    /// pipeline production uses (`TuiApp::render_normal`). The caller is
    /// responsible for terminal setup (raw mode, alternate screen).
    pub fn render(&mut self) {
        self.render_normal_to(&mut smelt_term::Output);
        self.settle_previews(&mut std::io::stdout());
    }

    /// Render variant that exercises the full projection pipeline (layout,
    /// transcript/prompt/status sync, completer overlay) but throws the
    /// final compositor diff into a sink instead of stdout. Intended for
    /// the fuzz loop: every per-frame code path under `content/*` and the
    /// `compositor:*` perf scopes runs, so renderer bugs (cursor /
    /// scroll_top / tail-follow / parser projection) become reachable
    /// under fuzz without per-iteration megabytes of ANSI bytes hitting
    /// libFuzzer's log file.
    pub fn render_silent(&mut self) {
        self.render_unchecked();
        self.assert_render_layout_invariants();
        self.assert_prompt_cursor_projection();
    }

    /// [`Self::render_silent`] without its layout checks, for timed code: users
    /// never pay for those.
    pub(crate) fn render_unchecked(&mut self) {
        let mut sink = std::io::sink();
        self.render_normal_to(&mut sink);
        self.settle_previews(&mut sink);
    }

    /// Render exactly one production frame, also while a session preview is
    /// being read.
    pub fn render_unsettled_silent(&mut self) -> smelt_edit::SnapshotFrame {
        self.render_normal_to(&mut std::io::sink());
        self.assert_render_layout_invariants();
        self.assert_prompt_cursor_projection();
        self.tui.ui.flushed_snapshot()
    }

    /// Render one frame and return the resulting `SnapshotFrame`. Used
    /// by the app-level storybook harness; `render_normal_to` updates the
    /// compositor snapshot buffer as a side effect of composing layers, so
    /// `flushed_snapshot()` captures that exact frame without running a second,
    /// callback-free UI render. ANSI bytes are written to a sink so tests stay quiet.
    pub fn render_to_frame(&mut self) -> smelt_edit::SnapshotFrame {
        let mut sink = std::io::sink();
        self.render_normal_to(&mut sink);
        self.settle_previews(&mut sink);
        self.tui.ui.flushed_snapshot()
    }

    /// Run Lua animations against the virtual wall clock. The harness
    /// otherwise freezes `smelt.time.now_ms` at 0 for snapshot determinism.
    pub(crate) fn animate_with_virtual_clock(&mut self) {
        self.run_lua_result("smelt.time.now_ms = function() return _G.animation_now or 0 end")
            .unwrap();
    }

    /// Advance the virtual clock by `ms`, publish it to Lua animations, fire the
    /// timers that came due and render one frame without waiting for session
    /// previews.
    pub fn advance_animation(&mut self, ms: u64) -> smelt_edit::SnapshotFrame {
        self.feed_one(SourceEvent::Tick(ms));
        self.tui
            .lua
            .lua()
            .globals()
            .set(
                "animation_now",
                protocol::clock::unix_time_ms(self.tui.core.clock.as_ref()),
            )
            .unwrap();
        self.tui.tick_timers();
        self.tui.publish_diff_signals();
        self.render_unsettled_silent()
    }

    /// Style of the working indicator's dot: the cell after the prompt bar's
    /// left edge on the first rule row of `frame`.
    pub(crate) fn working_dot_style(&self, frame: &smelt_edit::SnapshotFrame) -> Option<String> {
        self.bar_cell_style(frame, 2)
    }

    /// Text of the cells painted with `group`'s background in a fresh frame,
    /// one line per screen row that has any, so tests assert what the user sees.
    pub(crate) fn highlighted_text(&mut self, group: &str) -> Vec<String> {
        let bg = self.tui.ui.theme().get(group).bg;
        assert!(bg.is_some(), "highlight group {group} has no background");
        let frame = self.render_to_frame();
        frame
            .rows
            .iter()
            .zip(&frame.styles)
            .filter_map(|(row, styles)| {
                let text: String = smelt_buffer::cell_width::grapheme_indices(row)
                    .zip(styles)
                    .filter(|(_, style)| style.bg == bg)
                    .map(|((_, grapheme), _)| grapheme)
                    .collect();
                (!text.is_empty()).then_some(text)
            })
            .collect()
    }

    /// Feed one mouse event at screen `(column, row)`, then repaint.
    pub fn mouse(&mut self, kind: crossterm::event::MouseEventKind, (column, row): (u16, u16)) {
        self.feed_one(SourceEvent::Term(crossterm::event::Event::Mouse(
            crossterm::event::MouseEvent {
                kind,
                column,
                row,
                modifiers: crossterm::event::KeyModifiers::NONE,
            },
        )));
        self.render_silent();
    }

    /// Screen `(column, row)` where `needle` starts on the last frame row
    /// that shows it.
    pub(crate) fn screen_position(&mut self, needle: &str) -> Option<(u16, u16)> {
        let frame = self.render_to_frame();
        frame.rows.iter().enumerate().rev().find_map(|(y, row)| {
            let byte = row.find(needle)?;
            let x = smelt_buffer::cell_width::grapheme_indices(&row[..byte]).count();
            Some((x as u16, y as u16))
        })
    }

    /// Style of the cell at `col` on the status bar of `frame`, which draws in
    /// the layout's gap row above the prompt.
    pub(crate) fn bar_cell_style(
        &self,
        frame: &smelt_edit::SnapshotFrame,
        col: usize,
    ) -> Option<String> {
        let row = usize::from(
            self.tui
                .ui
                .split_rect(crate::app::PROMPT_WIN)?
                .y
                .checked_sub(1)?,
        );
        frame.styles_text().lines().skip(1).find_map(|line| {
            let mut parts = line.split_whitespace();
            let y: usize = parts.next()?.parse().ok()?;
            let x: usize = parts.next()?.parse().ok()?;
            let len: usize = parts.next()?.parse().ok()?;
            (y == row && x <= col && col < x + len).then(|| parts.collect::<Vec<_>>().join(" "))
        })
    }

    /// Top row of the scrollbar thumb painted in the last flushed frame,
    /// relative to `track.start`. Thumb cells carry the theme's
    /// `SmeltScrollbarThumb` background.
    pub(crate) fn painted_scrollbar_thumb_top(
        &self,
        col: u16,
        track: std::ops::Range<u16>,
    ) -> Option<u16> {
        let thumb = self.tui.ui.theme().get("SmeltScrollbarThumb");
        let thumb_bg = thumb.bg.or(thumb.fg)?;
        let frame = self.tui.ui.flushed_snapshot();
        track.clone().find_map(|row| {
            frame
                .style_at(col, row)
                .is_some_and(|style| style.bg == Some(thumb_bg))
                .then(|| row - track.start)
        })
    }

    fn settle_previews(&mut self, out: &mut impl std::io::Write) {
        let deadline = super::wait_deadline();
        while self.tui.session_preview.is_reading() {
            super::assert_before(deadline, "session previews to settle");
            self.deliver_app_event(out);
        }
    }

    fn deliver_app_event(&mut self, out: &mut impl std::io::Write) {
        let deadline = super::wait_deadline();
        let event = loop {
            if let Ok(event) = self.tui.events.try_recv() {
                break event;
            }
            super::assert_before(deadline, "a session preview to be read");
            std::thread::sleep(super::POLL_INTERVAL);
        };
        self.tui.handle_event(event);
        if self.tui.frame_scheduler.has_pending() {
            self.tui.render_normal_to(out);
        }
    }

    /// The frame last presented to the terminal.
    pub(crate) fn presented_frame(&self) -> smelt_edit::SnapshotFrame {
        self.tui.ui.flushed_snapshot()
    }

    /// Renders a frame, and one more after each of `events`.
    pub(crate) fn frames_of(
        &mut self,
        events: impl IntoIterator<Item = SourceEvent>,
    ) -> Vec<smelt_edit::SnapshotFrame> {
        let mut frames = vec![self.render_to_frame()];
        for event in events {
            self.feed_one(event);
            frames.push(self.render_to_frame());
        }
        frames
    }

    /// Resize the app's surface to `(width, height)`. Used by replay
    /// drivers that own a real terminal and need to match the app's
    /// internal grid to the OS-reported size.
    pub fn set_terminal_size(&mut self, width: u16, height: u16) {
        self.tui.handle_resize(width, height);
    }

    /// Renders one frame of the UI, with what the session did meanwhile.
    pub(crate) fn render_normal_to<W: std::io::Write>(&mut self, out: &mut W) {
        self.sync();
        self.tui.render_normal_to(out);
    }

    pub(crate) fn dispatch_engine_event(&mut self, event: EngineEvent) -> bool {
        let goes_on = self.session.dispatch_engine_event(event);
        self.sync();
        goes_on
    }

    pub(crate) fn dispatch_term(&mut self, ev: Event) {
        if self
            .tui
            .dispatch_batched_terminal_event(ev, &mut std::io::sink())
        {
            self.quit = true;
            self.actions.push(Action::Quit);
        }
    }

    /// Feed terminal events that arrive in one read, as a burst of keys may:
    /// the render loop dispatches them all, then reports window events once.
    pub(crate) fn feed_batch<I>(&mut self, events: I)
    where
        I: IntoIterator<Item = Event>,
    {
        for ev in events {
            self.dispatch_term(ev);
        }
        self.tui.deliver_window_events();
        self.tui.pump_lua();
        self.tui.poll_lifecycle();
        self.sync();
        self.drain_cmd();
    }

    pub fn feed<I>(&mut self, events: I)
    where
        I: IntoIterator<Item = SourceEvent>,
    {
        for ev in events {
            self.feed_one(ev);
        }
    }

    /// Type a single character key with no modifiers.
    pub fn type_char(&mut self, c: char) {
        self.press_mod(KeyCode::Char(c), KeyModifiers::NONE);
    }

    /// Type each char of `s` as a separate keystroke.
    pub fn type_text(&mut self, s: &str) {
        for c in s.chars() {
            if c == '\n' {
                self.press_mod(KeyCode::Enter, KeyModifiers::SHIFT);
            } else {
                self.type_char(c);
            }
        }
    }

    /// Types each char of `s` before the session answers any of them.
    pub(crate) fn type_at_once(&mut self, s: &str) {
        self.feed_batch(
            s.chars()
                .map(|c| key_press(KeyCode::Char(c), KeyModifiers::NONE)),
        );
    }

    /// Let the moment pass in which a dialog the agent opened ignores keys.
    pub fn pass_dialog_key_guard(&mut self) {
        self.clock.advance(Duration::from_millis(
            crate::app::dialog::DIALOG_KEY_GUARD_MS,
        ));
    }

    pub fn press(&mut self, code: KeyCode) {
        self.press_mod(code, KeyModifiers::NONE);
    }

    pub fn press_mod(&mut self, code: KeyCode, mods: KeyModifiers) {
        self.feed_one(SourceEvent::Term(key_press(code, mods)));
    }

    pub(crate) fn inject_engine(&self, ev: EngineEvent) -> Result<(), Box<EngineEvent>> {
        let Some(injector) = self.output_injector.as_ref() else {
            return Err(Box::new(ev));
        };
        injector.send(ev)
    }

    pub(crate) fn inject_host_call(
        &self,
        call: engine::HostCall,
    ) -> Result<(), Box<engine::HostCall>> {
        let Some(injector) = self.output_injector.as_ref() else {
            return Err(Box::new(call));
        };
        injector.send_host_call(call)
    }

    pub(crate) fn try_receive_engine_output(
        &mut self,
    ) -> Result<engine::EngineOutput, tokio::sync::mpsc::error::TryRecvError> {
        self.session.core.engine.try_recv_output()
    }

    /// Drain `UiCommand`s buffered on the engine channel into the action log.
    pub(super) fn drain_cmd(&mut self) {
        self.sync();
        self.wait_for_writer_startup();
        let Some(cmd_rx) = self.cmd_rx.as_mut() else {
            return;
        };
        while let Ok(cmd) = cmd_rx.try_recv() {
            self.actions.push(Action::EngineSend(Box::new(cmd)));
        }
    }

    /// Takes every `UiCommand` sent to the engine since the last drain, whether
    /// still buffered on the channel or already moved into the action log.
    pub(crate) fn drain_engine_sends(&mut self) -> Vec<UiCommand> {
        self.drain_cmd();
        let mut out = Vec::new();
        for action in std::mem::take(&mut self.actions) {
            match action {
                Action::EngineSend(cmd) => out.push(*cmd),
                action => self.actions.push(action),
            }
        }
        out
    }

    pub fn actions(&self) -> &[Action] {
        &self.actions
    }

    pub(crate) fn clear_actions(&mut self) {
        self.actions.clear();
    }

    pub fn quit_requested(&self) -> bool {
        self.quit
    }

    /// Snapshot the public-facing state at this instant.
    pub fn state(&self) -> AppSnapshot {
        let cmdline_open = self.tui.ui.named_win("smelt.command_line").is_some();
        let cmdline_text = if cmdline_open {
            cmdline_text(&self.tui)
        } else {
            String::new()
        };
        let prompt_text = self
            .tui
            .ui
            .buf(crate::app::PROMPT_EDIT_BUF)
            .map(|b| b.source().to_string())
            .unwrap_or_default();
        let vim_mode = self
            .tui
            .ui
            .win(crate::app::PROMPT_WIN)
            .map(|w| w.vim_mode())
            .unwrap_or(VimMode::Insert);
        AppSnapshot {
            app_focus: self.tui.app_focus,
            vim_mode,
            cmdline_open,
            cmdline_text,
            focused_overlay: self.tui.ui.focused_overlay(),
            active_modal: self.tui.ui.active_modal(),
            picker_count: self.picker_count(),
            prompt_text,
            queued_inputs: self.queued_texts(),
            agent_running: self.session.agent_is_running(),
            term_focused: self.tui.screen.focused(),
            quit_requested: self.quit,
            notification: self.notification_win(),
            pending_quit: self.tui.quit_is_pending(),
        }
    }
}
