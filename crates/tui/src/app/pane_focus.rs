//! Keep primary pane focus and transcript cursor state in sync with the editor.

use crate::app::TuiApp;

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

    /// Warm up the content pane on focus switch: clamp cpos and sync cursor state.
    /// Without this, a resumed session has stale state and the first key is a no-op.
    /// A transcript following its newest output is read at the bottom, so the
    /// cursor lands on its last line, as `G` would put it; one scrolled back
    /// keeps the cursor where the reader is.
    pub(crate) fn refocus_content(&mut self) {
        let viewport = self.viewport_rows_estimate();
        let win_id = crate::app::TRANSCRIPT_WIN;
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

    /// [`Self::focus_window`] for Lua, which can focus a window before the layout
    /// that shows it is mounted: the focus then follows once it is.
    pub(crate) fn focus_window_once_mounted(&mut self, id: crate::smelt_edit::WinId) {
        let focused = self.focus_window(id);
        let owner = self.lua_owner();
        // A source can request focus while its first layout is being built,
        // after the pending refresh was consumed but before the leaf mounts.
        if !focused
            && self.ui.active_modal().is_none()
            && (owner.layout_refresh_pending()
                || smelt_core::lua::reg::RegistrationScope::owns("window", id.0))
        {
            owner.request_focus_after_layout(id);
        }
    }

    pub(crate) fn focus_transcript(&mut self) -> bool {
        if !self.focus_window(crate::app::TRANSCRIPT_WIN) {
            return false;
        }
        self.refocus_content();
        true
    }

    pub(crate) fn resize_window(
        &mut self,
        id: crate::smelt_edit::WinId,
        axis: crate::smelt_edit::layout::Axis,
        delta: i32,
    ) -> bool {
        let resized = self.ui.resize_window(id, axis, delta);
        if resized {
            self.refresh_main_layout();
        }
        resized
    }
}

#[cfg(test)]
mod tests {
    use crate::app::{test_harness::TestApp, AppFocus};
    use crossterm::event::{KeyCode, KeyModifiers};

    #[test]
    fn ctrl_w_starts_pane_chord_without_toggling_focus() {
        let mut app = TestApp::builder().build();
        app.press_mod(KeyCode::Char('w'), KeyModifiers::CONTROL);
        assert_eq!(app.tui.app_focus, AppFocus::Prompt);
        assert!(app.tui.timers.pending_chord.is_some());
    }

    #[test]
    fn pane_chord_toggles_to_content_only_when_transcript_has_content() {
        let mut app = TestApp::builder().build();
        app.toggle_pane_focus();
        assert_eq!(app.tui.app_focus, AppFocus::Prompt);
        app.tui.push_block(smelt_core::Block::Text {
            content: "content".into(),
        });
        app.toggle_pane_focus();
        assert_eq!(app.tui.app_focus, AppFocus::Content);
        assert!(app.tui.timers.pending_chord.is_none());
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
            game:key("j", function() hit_j = true end)
            game:key("x", function() hit_x = true end)
            game:focus()
        "#,
        )
        .unwrap();
        app.render_silent();
        assert!(app.tui.ui.focused_overlay().is_some());

        app.press_mod(KeyCode::Char('w'), KeyModifiers::CONTROL);
        app.press(KeyCode::Char('x'));
        app.press(KeyCode::Char('j'));
        app.run_lua_result("assert(hit_x and hit_j); hit_j = false")
            .unwrap();
        app.press_mod(KeyCode::Char('w'), KeyModifiers::CONTROL);
        app.press(KeyCode::Char('j'));
        app.run_lua_result("assert(not hit_j)").unwrap();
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
    fn plugin_can_replace_pane_navigation_and_choose_the_timeout() {
        let mut app = TestApp::builder().build();
        app.run_lua_result(
            r#"
            smelt.win.navigation:remove()
            local old = smelt.keymap.timeout('<C-w>', 50)
            smelt.keymap.timeout('<C-w>', 100)
            old:remove()
            smelt.keymap.set('', '<C-w>j', function()
                assert(smelt.win.current():focused())
                hits = (hits or 0) + 1
            end)
        "#,
        )
        .unwrap();
        app.press_mod(KeyCode::Char('w'), KeyModifiers::CONTROL);
        app.type_char('k');
        assert_eq!(app.state().prompt_text, "k");
        for delay in [99, 100] {
            app.press_mod(KeyCode::Char('w'), KeyModifiers::CONTROL);
            app.feed_one(crate::app::test_harness::SourceEvent::Tick(delay));
            app.type_char('j');
        }
        assert_eq!(app.lua_int_global("hits"), Some(1));
        assert_eq!(app.state().prompt_text, "kj");
    }

    #[test]
    fn non_navigation_key_clears_pending_pane_chord() {
        let mut app = TestApp::builder().build();
        app.press_mod(KeyCode::Char('w'), KeyModifiers::CONTROL);
        app.press(KeyCode::Char('x'));
        assert_eq!(app.state().prompt_text, "x");
        assert_eq!(app.tui.app_focus, AppFocus::Prompt);
        assert!(app.tui.timers.pending_chord.is_none());
    }
}
