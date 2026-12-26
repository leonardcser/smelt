//! Windows that run a program in a terminal of its own.
//!
//! Such a window shows either the program, which then gets every key but
//! those bound in Terminal mode, or its output so far as read-only text, to
//! scroll, search and copy. The program lives as long as the window.

use std::sync::Arc;

use crossterm::event::{Event, KeyEvent, MouseButton, MouseEvent, MouseEventKind};
use smelt_buffer::buffer::{LineDecoration, SpanMeta};
use smelt_core::part::Part;
use smelt_core::theme::intern_anonymous_style;
use smelt_pty::Terminal;
use smelt_term::grid::GridSlice;

use crate::app::lua_bridge::KeymapReach;
use crate::app::{AppEvent, EventOutcome, PendingChord, PendingChordPolicy, TuiApp};
use smelt_edit::{HitTarget, Payload, Screen, Style, WinEvent, WinId};

/// The program a window owns. Handles to it do not keep it running.
struct Program(Arc<Terminal>);

impl Drop for Program {
    fn drop(&mut self) {
        self.0.stop();
    }
}

impl Screen for Program {
    fn paint(&self, slice: &mut GridSlice<'_>, base: Style, cursor: Option<Style>) {
        self.0.paint(slice, base, cursor);
    }
}

/// A mouse button held down on a program.
pub(crate) struct ProgramPress {
    win: WinId,
    /// Where it went down, when the program does not read the mouse: a drag
    /// then selects text of its output.
    select_from: Option<MouseEvent>,
}

impl TuiApp {
    /// Run `command` in `win`, in place of any program there.
    pub(crate) fn run_program(
        &mut self,
        win: WinId,
        mut command: smelt_pty::Command,
    ) -> Result<Arc<Terminal>, String> {
        if tokio::runtime::Handle::try_current().is_err() {
            return Err("programs need a running event loop".into());
        }
        command.cwd = Some(match command.cwd {
            Some(cwd) => self.core.env.cwd().join(cwd),
            None => self.core.env.cwd().to_path_buf(),
        });
        let window = self.ui.win_mut(win).ok_or("the window is closed")?;
        let events = self.event_sender.clone();
        let terminal = Arc::new(Terminal::spawn(command, move |event| {
            let _ = events.send(AppEvent::Program { win, event });
        }));
        window.set_screen(Arc::new(Program(Arc::clone(&terminal))));
        Ok(terminal)
    }

    /// The program of `win`, running or not.
    pub(crate) fn program(&self, win: WinId) -> Option<&Arc<Terminal>> {
        self.ui
            .win(win)?
            .screen::<Program>()
            .map(|program| &program.0)
    }

    /// The programs that run and their windows, in the order those opened.
    pub(crate) fn running_programs(&self) -> Vec<(WinId, Arc<Terminal>)> {
        let mut programs: Vec<_> = self
            .ui
            .iter_wins()
            .filter_map(|(win, window)| Some((win, &window.screen::<Program>()?.0)))
            .filter(|(_, program)| program.is_running())
            .map(|(win, program)| (win, Arc::clone(program)))
            .collect();
        programs.sort_unstable_by_key(|(win, _)| win.0);
        programs
    }

    /// The focused window, when keys go to its program.
    pub(crate) fn focused_program(&self) -> Option<WinId> {
        self.ui.focus().filter(|&win| self.shows_program(win))
    }

    fn shows_program(&self, win: WinId) -> bool {
        self.ui.win(win).is_some_and(|window| window.shows_screen())
    }

    /// Show the output of the program so far instead of the program.
    /// Returns false when the window already does, or has no program.
    pub(crate) fn browse_program(&mut self, win: WinId) -> bool {
        if !self.shows_program(win) {
            return false;
        }
        let Some(cursor) = self.load_program_output(win) else {
            return false;
        };
        let Some(buf) = self.ui.win(win).map(|window| window.buf) else {
            return false;
        };
        if let (Some(window), Some(buf)) = self.ui.win_and_buf_mut(win, buf) {
            window.show_screen(false);
            window.view_from(buf, cursor.top, cursor.row, cursor.column);
        }
        self.fire_program_event(win, WinEvent::ProgramMode);
        true
    }

    /// Type into the program of `win` again. Returns false when it ended or
    /// the window already shows it.
    pub(crate) fn resume_program(&mut self, win: WinId) -> bool {
        if self.shows_program(win)
            || !self
                .program(win)
                .is_some_and(|program| program.is_running())
        {
            return false;
        }
        if let Some(window) = self.ui.win_mut(win) {
            window.show_screen(true);
        }
        self.fire_program_event(win, WinEvent::ProgramMode);
        true
    }

    /// Put the output of the program in the buffer of its window. Returns
    /// where the screen of the program and its cursor are in it.
    fn load_program_output(&mut self, win: WinId) -> Option<OutputPosition> {
        let output = self.program(win)?.snapshot();
        let buf = self.ui.win_buf_mut(win)?;
        let mut rebuild = buf.begin_rendered_lines_rebuild();
        rebuild.lines.clear();
        for (row, line) in output.lines.into_iter().enumerate() {
            for (cells, style) in line.spans {
                let group = intern_anonymous_style(style);
                let meta = SpanMeta::default();
                rebuild
                    .metadata
                    .push_highlight(row, cells.start, cells.end, group, meta);
            }
            let decoration = LineDecoration {
                soft_wrapped: line.continues,
                ..LineDecoration::default()
            };
            rebuild.metadata.push_decoration(row, decoration);
            rebuild.lines.push(line.text);
        }
        buf.finish_rendered_lines_rebuild(rebuild);
        Some(OutputPosition {
            top: output.screen as u64,
            row: output.cursor.0,
            column: output.cursor.1,
        })
    }

    pub(crate) fn handle_program_event(&mut self, win: WinId, event: smelt_pty::Event) {
        use smelt_pty::Event as ProgramEvent;
        let Some(program) = self.program(win) else {
            return;
        };
        match event {
            ProgramEvent::Changed => {}
            ProgramEvent::Title => self.fire_program_event(win, WinEvent::ProgramTitle),
            ProgramEvent::Copy(text) => {
                if let Err(error) = self.clipboard.write(&text) {
                    self.notify_warn(format!("terminal copy failed: {error}"));
                }
            }
            ProgramEvent::Bell => {
                // Without a terminal there is nothing to ring.
                let _ = self.write_terminal_control(b"\x07");
            }
            // An earlier program of the window ended.
            ProgramEvent::Exited if program.is_running() => {}
            ProgramEvent::Exited => {
                if !self.browse_program(win) {
                    // The user keeps the place they browsed to.
                    self.load_program_output(win);
                }
                self.fire_program_event(win, WinEvent::ProgramExited);
            }
        }
    }

    fn fire_program_event(&mut self, win: WinId, event: WinEvent) {
        self.ui
            .fire_win_event(win, event, Payload::None, &mut self.lua.ui_callback());
        self.flush_lua_callbacks();
    }

    /// Tell programs whether their window has the focus.
    pub(crate) fn sync_program_focus(&self) {
        let focus = self.ui.focus().filter(|_| self.screen.focused());
        for (win, window) in self.ui.iter_wins() {
            if let Some(program) = window.screen::<Program>() {
                program.0.focus(focus == Some(win));
            }
        }
    }

    /// Pass a key or paste to the focused program, unless a binding takes it.
    /// False when no program has the focus.
    pub(crate) fn send_to_program(&mut self, event: &Event) -> bool {
        let Some(win) = self.focused_program() else {
            return false;
        };
        self.expire_pending_keymap_chord();
        match event {
            Event::Key(key) => self.dispatch_program_key(win, *key),
            Event::Paste(text) => {
                if let Some(pending) = self.timers.pending_chord.take() {
                    self.release_chord(pending);
                }
                if let Some(program) = self.program(win) {
                    program.paste(text);
                }
            }
            _ => return false,
        }
        true
    }

    /// Run the binding `key` completes, or hold it back while it may still
    /// complete one. The program gets every other key.
    fn dispatch_program_key(&mut self, win: WinId, key: KeyEvent) {
        let pending = self.timers.pending_chord.take();
        let mut pending = pending
            .filter(|pending| pending.program == Some(win))
            .unwrap_or(PendingChord {
                keys: Vec::new(),
                vim_mode_at_start: None,
                policy: PendingChordPolicy::Sticky,
                program: Some(win),
            });
        if crate::keymap::chord_string(key).is_none() {
            self.release_chord(pending);
            self.send_program_keys(win, &[key]);
            return;
        }
        pending.keys.push(key);
        let chain = self.keymap_chain();
        let matched = self
            .lua
            .shared()
            .keymaps()
            .match_chord(&chain.frames(), &pending.tokens());
        let Some(matched) = matched else {
            self.release_chord(pending);
            return;
        };
        let skipped: Vec<_> = pending.keys.drain(..matched.skipped).collect();
        self.send_program_keys(win, &skipped);
        if matched.exact
            && self
                .run_lua_keymap(KeymapReach::All, &matched.sequence, &[])
                .is_some()
        {
            return;
        }
        if !matched.longer {
            self.release_chord(pending);
            return;
        }
        if pending.keys.len() == 1 || matched.skipped > 0 {
            pending.policy = self.chord_policy(pending.keys[0]);
        }
        self.timers.pending_chord = Some(pending);
    }

    /// Give up on a chord. A program gets the keys held back from it.
    pub(crate) fn release_chord(&self, pending: PendingChord) {
        if let Some(win) = pending.program {
            self.send_program_keys(win, &pending.keys);
        }
    }

    fn send_program_keys(&self, win: WinId, keys: &[KeyEvent]) {
        if let Some(program) = self.program(win) {
            keys.iter().for_each(|key| program.key(*key));
        }
    }

    /// Handle a mouse event on a program. `None` leaves it to the window.
    pub(crate) fn handle_program_mouse(&mut self, me: MouseEvent) -> Option<EventOutcome> {
        let held = matches!(me.kind, MouseEventKind::Drag(_) | MouseEventKind::Up(_));
        match self.program_press.take() {
            Some(press) if held => return self.handle_program_drag(press, me),
            _ => {}
        }
        let Some(HitTarget::Window(win)) = self.ui.hit_test(me.column, me.row) else {
            return None;
        };
        if !self.shows_program(win) {
            // Scrolling past the end of its output leads back to the program.
            let resumed = me.kind == MouseEventKind::ScrollDown
                && self.output_at_end(win)
                && self.resume_program(win);
            return resumed.then_some(EventOutcome::Noop);
        }
        match me.kind {
            MouseEventKind::Down(button) => {
                self.dismiss_popup_on_press_outside(me.column, me.row);
                if !self.focus_window(win) {
                    return Some(EventOutcome::Noop);
                }
                let sent = self.send_program_mouse(win, me);
                if sent || button == MouseButton::Left {
                    self.program_press = Some(ProgramPress {
                        win,
                        select_from: (!sent).then_some(me),
                    });
                }
                Some(EventOutcome::Noop)
            }
            MouseEventKind::Moved => {
                if self
                    .program(win)
                    .is_some_and(|program| program.tracks_pointer())
                {
                    self.send_program_mouse(win, me);
                }
                None
            }
            MouseEventKind::ScrollUp => {
                if self.send_program_mouse(win, me) {
                    return Some(EventOutcome::Noop);
                }
                self.browse_program(win);
                None
            }
            _ => {
                self.send_program_mouse(win, me);
                Some(EventOutcome::Noop)
            }
        }
    }

    /// Whether the last row of `win` is in view, with nothing selected.
    fn output_at_end(&self, win: WinId) -> bool {
        let window = self.ui.win(win);
        window.is_some_and(|window| {
            let view = window.viewport.map(|view| view.rect.height);
            let buf = self.ui.buf(window.buf);
            view.zip(buf).is_some_and(|(rows, buf)| {
                window.is_at_tail(buf, rows) && !window.selection_active()
            })
        })
    }

    fn handle_program_drag(&mut self, press: ProgramPress, me: MouseEvent) -> Option<EventOutcome> {
        let win = press.win;
        let released = matches!(me.kind, MouseEventKind::Up(_));
        let Some(start) = press.select_from else {
            self.send_program_mouse(win, me);
            if !released {
                self.program_press = Some(press);
            }
            return Some(EventOutcome::Noop);
        };
        if released {
            return Some(EventOutcome::Noop);
        }
        self.browse_program(win);
        self.handle_mouse(start);
        None
    }

    /// Send a mouse event to the program of `win`, kept inside its window.
    /// False when the program has no use for it.
    fn send_program_mouse(&self, win: WinId, me: MouseEvent) -> bool {
        let rect = self.ui.win(win).and_then(|window| window.viewport);
        let (Some(rect), Some(program)) = (rect.map(|view| view.rect), self.program(win)) else {
            return false;
        };
        let inside = |at: u16, start: u16, length: u16| {
            at.saturating_sub(start).min(length.saturating_sub(1))
        };
        program.mouse(MouseEvent {
            column: inside(me.column, rect.x, rect.width),
            row: inside(me.row, rect.y, rect.height),
            ..me
        })
    }
}

/// Where the screen of a program is in its output.
struct OutputPosition {
    top: u64,
    row: usize,
    column: u16,
}
