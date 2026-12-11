//! Shared `Ctrl-W` pane navigation and resizing chords.

use crate::app::{EventOutcome, TuiApp};
use crossterm::event::{Event, KeyCode};
use std::time::Duration;

/// Max inter-key gap between `Ctrl-W` and its follow-up key.
const PANE_CHORD_WINDOW: Duration = Duration::from_millis(750);

impl TuiApp {
    /// Focus a window and keep the logical app pane in sync when the target is
    /// one of the two primary panes.
    pub(crate) fn focus_window(&mut self, win: crate::smelt_edit::WinId) -> bool {
        if !self.ui.set_focus(win) {
            return false;
        }
        match win {
            crate::app::PROMPT_WIN => self.app_focus = crate::app::AppFocus::Prompt,
            crate::app::TRANSCRIPT_WIN => self.app_focus = crate::app::AppFocus::Content,
            _ => {}
        }
        true
    }

    /// The primary pane the user is driving, or `None` while another window,
    /// such as an overlay, a dialog or a side split, holds focus.
    pub(crate) fn focused_pane(&self) -> Option<crate::app::AppFocus> {
        match self.ui.focus() {
            None => Some(self.app_focus),
            Some(crate::app::PROMPT_WIN) => Some(crate::app::AppFocus::Prompt),
            Some(crate::app::TRANSCRIPT_WIN) => Some(crate::app::AppFocus::Content),
            Some(_) => None,
        }
    }

    pub(crate) fn handle_pane_chord(&mut self, ev: &Event) -> Option<EventOutcome> {
        use crossterm::event::KeyModifiers as M;
        let Event::Key(k) = ev else { return None };

        let now = self.core.clock.instant_now();
        if let Some(started) = self.timers.pending_pane_chord {
            if now.duration_since(started) < PANE_CHORD_WINDOW {
                self.timers.pending_pane_chord = None;
                if matches!(k.modifiers, M::NONE | M::SHIFT) {
                    use crate::smelt_edit::layout::Axis;
                    let resize = match k.code {
                        KeyCode::Char('<') => Some((Axis::Horizontal, -4)),
                        KeyCode::Char('>') => Some((Axis::Horizontal, 4)),
                        KeyCode::Char('-') => Some((Axis::Vertical, -1)),
                        KeyCode::Char('+') => Some((Axis::Vertical, 1)),
                        _ => None,
                    };
                    if let Some(win) = self.ui.focus() {
                        if let Some((axis, delta)) = resize {
                            self.ui.resize_window(win, axis, delta);
                            self.refresh_main_layout();
                            return Some(EventOutcome::Redraw);
                        }
                        if k.code == KeyCode::Char('=') {
                            self.ui.equalize_window(win);
                            return Some(EventOutcome::Redraw);
                        }
                    }
                }
                use crate::smelt_edit::FocusMove;
                let step = match (k.code, k.modifiers) {
                    (KeyCode::Char('w'), _) => Some(FocusMove::Next),
                    (KeyCode::Char('W' | 'p'), _) => Some(FocusMove::Prev),
                    (KeyCode::Char('h'), M::NONE) => Some(FocusMove::Left),
                    (KeyCode::Char('l'), M::NONE) => Some(FocusMove::Right),
                    (KeyCode::Char('k'), M::NONE) => Some(FocusMove::Up),
                    (KeyCode::Char('j'), M::NONE) => Some(FocusMove::Down),
                    _ => None,
                };
                if let Some(step) = step {
                    // A floating window moves between its own windows. With no
                    // window that way, go back to the pane under it, the one
                    // that had focus before the window took it.
                    if self.ui.focused_overlay().is_some() {
                        if !self.ui.focus_move(step) {
                            self.focus_pane(self.app_focus);
                        }
                    } else if self.focused_pane().is_none() {
                        // A split or decoration window goes back to the pane
                        // that had focus before it.
                        self.focus_pane(self.app_focus);
                    } else {
                        self.toggle_pane_focus();
                    }
                    return Some(EventOutcome::Redraw);
                }
                return None;
            }
            self.timers.pending_pane_chord = None;
        }

        if k.code == KeyCode::Char('w') && k.modifiers.contains(M::CONTROL) {
            self.timers.pending_pane_chord = Some(now);
            return Some(EventOutcome::Noop);
        }
        None
    }

    pub(crate) fn toggle_pane_focus(&mut self) {
        let target = match self.app_focus {
            crate::app::AppFocus::Prompt => crate::app::AppFocus::Content,
            crate::app::AppFocus::Content => crate::app::AppFocus::Prompt,
        };
        if target == crate::app::AppFocus::Content && !self.has_transcript_content() {
            return;
        }
        self.focus_pane(target);
    }

    /// Focus one of the two primary panes.
    fn focus_pane(&mut self, pane: crate::app::AppFocus) {
        self.focus_window(pane.win());
        self.app_focus = pane;
        if pane == crate::app::AppFocus::Content {
            self.refocus_content();
        }
    }

    /// Warm up the content pane on focus switch: clamp cpos and sync cursor state.
    /// Without this, a resumed session has stale state and the first key is a no-op.
    /// A transcript following its newest output is read at the bottom, so the
    /// cursor lands on its last line, as `G` would put it; one scrolled back
    /// keeps the cursor where the reader is.
    fn refocus_content(&mut self) {
        let viewport = self.viewport_rows_estimate();
        let win_id = self.well_known.transcript;
        let buf_id = self.transcript_win().buf;
        let (win, buf) = self.ui.win_and_buf_mut(win_id, buf_id);
        win.expect("transcript window")
            .refocus(buf.expect("transcript buffer"), viewport);
        self.snap_transcript_cursor();
        if self.win_uses_document_view(win_id) && self.transcript_win().is_following_tail() {
            let now = self.core.clock.instant_now();
            self.execute_document_view_command_for_win(
                win_id,
                crate::smelt_edit::DocumentCommand::Move {
                    motion: crate::smelt_edit::Motion::BufferEnd,
                    count: None,
                },
                viewport,
                now,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::AppFocus;
    use crossterm::event::{KeyEvent, KeyEventKind, KeyEventState, KeyModifiers};

    fn key(code: KeyCode, modifiers: KeyModifiers) -> Event {
        Event::Key(KeyEvent {
            code,
            modifiers,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        })
    }

    #[test]
    fn ctrl_w_starts_pane_chord_without_toggling_focus() {
        let mut app = crate::app::test_harness::TestApp::builder().build().tui;

        let outcome = app.handle_pane_chord(&key(KeyCode::Char('w'), KeyModifiers::CONTROL));

        assert!(matches!(outcome, Some(EventOutcome::Noop)));
        assert_eq!(app.app_focus, AppFocus::Prompt);
        assert!(app.timers.pending_pane_chord.is_some());
    }

    #[test]
    fn pane_chord_toggles_to_content_only_when_transcript_has_content() {
        let mut app = crate::app::test_harness::TestApp::builder().build().tui;
        app.handle_pane_chord(&key(KeyCode::Char('w'), KeyModifiers::CONTROL));
        let outcome = app.handle_pane_chord(&key(KeyCode::Char('j'), KeyModifiers::NONE));
        assert!(matches!(outcome, Some(EventOutcome::Redraw)));
        assert_eq!(app.app_focus, AppFocus::Prompt);

        app.push_block(smelt_core::Block::Text {
            content: "content".into(),
        });
        app.handle_pane_chord(&key(KeyCode::Char('w'), KeyModifiers::CONTROL));
        let outcome = app.handle_pane_chord(&key(KeyCode::Char('j'), KeyModifiers::NONE));
        assert!(matches!(outcome, Some(EventOutcome::Redraw)));
        assert_eq!(app.app_focus, AppFocus::Content);
        assert!(app.timers.pending_pane_chord.is_none());
    }

    #[test]
    fn pane_chord_leaves_a_floating_window_for_the_pane_under_it() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.tui.push_block(smelt_core::Block::Text {
            content: "content".into(),
        });
        app.run_lua_result(
            r#"
            game = smelt.win.new(smelt.buf.new(), { surface = "readonly_text" })
            smelt.overlay.new({ layout = smelt.ui.leaf(game), width = 10, height = 4, modal = false })
            game:focus()
        "#,
        )
        .unwrap();
        app.render_silent();
        assert!(app.tui.ui.focused_overlay().is_some());

        app.tui
            .handle_pane_chord(&key(KeyCode::Char('w'), KeyModifiers::CONTROL));
        let outcome = app
            .tui
            .handle_pane_chord(&key(KeyCode::Char('j'), KeyModifiers::NONE));

        assert!(matches!(outcome, Some(EventOutcome::Redraw)));
        assert_eq!(app.tui.app_focus, AppFocus::Prompt);
        assert_eq!(app.tui.ui.focus(), Some(crate::app::PROMPT_WIN));
        assert!(app.tui.ui.focused_overlay().is_none());
    }

    #[test]
    fn pane_chord_into_a_following_transcript_lands_on_its_last_line() {
        let mut app = crate::app::test_harness::TestApp::builder()
            .with_vim(true)
            .build();
        app.set_terminal_size(80, 24);
        // An answer streaming in, the view following it down.
        app.start_submitted_turn("where does the rounding happen?");
        for n in 0..40 {
            app.feed_one(crate::app::test_harness::SourceEvent::engine(
                protocol::EngineEvent::Turn(protocol::TurnEvent::TextDelta {
                    delta: format!("paragraph {n}\n\n"),
                }),
            ));
            app.render();
        }
        assert!(app.finish_turn());
        app.render();
        assert!(app.transcript_window().is_following_tail());

        app.press(KeyCode::Esc);
        app.press_mod(KeyCode::Char('w'), KeyModifiers::CONTROL);
        app.press(KeyCode::Char('k'));
        app.render();
        assert_eq!(app.tui.app_focus, AppFocus::Content);
        let landed = app
            .transcript_window()
            .row_cursor()
            .expect("transcript cursor");

        app.press(KeyCode::Char('G'));
        app.render();
        let bottom = app
            .transcript_window()
            .row_cursor()
            .expect("transcript cursor");
        assert_eq!(
            landed, bottom,
            "focus should land where G does, on the last line"
        );
    }

    #[test]
    fn non_navigation_key_clears_pending_pane_chord() {
        let mut app = crate::app::test_harness::TestApp::builder().build().tui;
        app.handle_pane_chord(&key(KeyCode::Char('w'), KeyModifiers::CONTROL));

        let outcome = app.handle_pane_chord(&key(KeyCode::Char('x'), KeyModifiers::NONE));

        assert!(outcome.is_none());
        assert_eq!(app.app_focus, AppFocus::Prompt);
        assert!(app.timers.pending_pane_chord.is_none());
    }
}
