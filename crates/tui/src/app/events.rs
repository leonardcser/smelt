use crate::app::lua_bridge::KeymapReach;
use crate::app::{EventOutcome, PendingChordPolicy, QueueStage, TuiApp};
use crate::input::Action as InputAction;
use crate::lua::keymaps::{KeymapResult, ScopeActionImpl};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use smelt_control::Action;
use smelt_core::part::Part;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GlobalLuaKeymapRoute {
    Dispatch,
    ObservePrefix,
    Skip,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StatefulViewerKeyDispatch {
    NotApplicable,
    Consumed,
    Passthrough {
        vim_dispatched_for: smelt_edit::WinId,
        global_keymap_checked: bool,
    },
}

impl TuiApp {
    // ── Terminal event dispatch ───────────────────────────────────────────

    /// Dispatch `ev`, one of a batch of terminal events handled before the
    /// next frame. An earlier event of the batch may have left a transcript
    /// projection to a target pending, such as the cursor move of `G`; it is
    /// resolved first, so `ev` reads the cursor and view it produced.
    /// Returns `true` if the app should quit.
    pub(crate) fn dispatch_batched_terminal_event<W: std::io::Write>(
        &mut self,
        ev: Event,
        out: &mut W,
    ) -> bool {
        if self.transcript.has_pending_target_projection() {
            self.dispatch_ui_window_events(false);
            self.render_normal_to(out);
        }
        self.dispatch_terminal_event(ev)
    }

    /// Returns `true` if the app should quit.
    pub(crate) fn dispatch_terminal_event(&mut self, ev: Event) -> bool {
        if matches!(&ev, Event::Key(key) if key.kind == KeyEventKind::Release) {
            return false;
        }

        let ev = match ev {
            Event::Mouse(me) => match self.receive_mouse(me) {
                Some(me) => Event::Mouse(me),
                None => return false,
            },
            ev => {
                self.scroll.cancel();
                ev
            }
        };
        if matches!(ev, Event::FocusGained | Event::FocusLost) {
            let focused = matches!(ev, Event::FocusGained);
            self.set_terminal_focus(focused);
            if focused {
                self.wheel_latch.enter(self.core.clock.instant_now());
            } else {
                self.ui.cancel_pointer_interaction();
            }
            // Paints read focus from `ctx.focused`.
            self.request_urgent_render();
            return false;
        }

        if matches!(ev, Event::Key(_) | Event::Paste(_) | Event::Mouse(_)) {
            self.timers.last_input = self.core.clock.instant_now();
        }
        if matches!(ev, Event::Key(_) | Event::Paste(_)) {
            if self.previews() {
                self.set_terminal_focus(true);
            }
            self.ui.finish_pointer_interaction_for_keyboard();
            if self.dialog_keys_guarded() {
                return false;
            }
        }

        if self.send_to_program(&ev) || self.hold_while_seeking(&ev) {
            return false;
        }

        // Overlay/modal focus: route keys through the focused leaf's keymap registry.
        // Mouse events fall through so wheel/scrollbar logic runs over the overlay rect.
        if self.ui.focused_overlay().is_some() || self.ui.active_modal().is_some() {
            if let Event::Resize(w, h) = ev {
                self.handle_resize(w, h);
                return false;
            }
            if matches!(&ev, Event::Key(_) | Event::Paste(_)) {
                if let Event::Paste(data) = ev {
                    if matches!(self.run_paste_fallback(data), smelt_edit::Status::Consumed) {
                        self.flush_lua_callbacks();
                    }
                    return false;
                }
                let Event::Key(k) = ev else { unreachable!() };
                if matches!(self.run_key_cascade(k), smelt_edit::Status::Consumed) {
                    self.flush_lua_callbacks();
                    return false;
                }
                self.flush_lua_callbacks();
                return false;
            }
            if !matches!(ev, Event::Mouse(_)) {
                return false;
            }
            // Mouse events fall through so wheel + scrollbar drag work on overlays.
        }

        // Background tasks can ask questions even between turns.
        if matches!(ev, Event::Key(_) | Event::Paste(_)) {
            self.timers.last_keypress = Some(self.core.clock.instant_now());
        }
        let outcome = self.dispatch_event(ev);

        // Notify Lua subscribers if the prompt buffer changed (drives filter-as-you-type pickers).
        self.emit_prompt_text_changed_if_dirty();
        self.emit_split_resizes();

        self.apply_event_outcome(outcome)
    }

    /// Settles `outcome`. Returns whether the app ends.
    fn apply_event_outcome(&mut self, outcome: EventOutcome) -> bool {
        match outcome {
            EventOutcome::Noop => {}
            EventOutcome::Quit => self.request_quit(None),
            EventOutcome::CancelAgent => {
                self.cancel_work();
            }
            EventOutcome::Submit { text, cut, stage } => self.submit_to_session(text, cut, stage),
        }
        self.quit_is_pending()
    }

    /// Submits the prompt for Lua as Enter (`Turn`) or steer (`Request`) does,
    /// such as from a completer or a rebound key. `text` replaces the prompt's
    /// text first. Steering an empty prompt does nothing.
    pub(crate) fn submit_prompt(&mut self, text: Option<String>, stage: QueueStage) {
        let action = {
            let mut pctx = crate::input::prompt_ctx_mut(&mut self.ui);
            if let Some(text) = text {
                self.prompt.input.replace_text(&mut pctx, text);
            }
            self.prompt.input.submit_action(&mut pctx, stage)
        };
        let outcome = self.dispatch_input_action(action);
        self.finish_outside_dispatch(outcome);
    }

    /// Settle `outcome` of work Lua started outside key dispatch, as the
    /// event loop does after a key.
    pub(super) fn finish_outside_dispatch(&mut self, outcome: EventOutcome) {
        self.emit_prompt_text_changed_if_dirty();
        self.emit_split_resizes();
        self.apply_event_outcome(outcome);
    }

    pub(super) fn commit_prompt_submission(&mut self, cut: crate::input::PromptCut) {
        let mut pctx = crate::input::prompt_ctx_mut(&mut self.ui);
        self.prompt.input.apply_cut(&mut pctx, cut);
        // Publish the edit before the submission runs, so a picker it opens
        // does not take the cleared prompt for its query.
        let _ = self.queue_prompt_text_changed_if_dirty();
    }

    /// Run post-submit edits before another key or deferred submit can change the draft.
    pub(super) fn emit_prompt_submit(&mut self, stage: QueueStage) {
        let event = smelt_core::signals::PromptSubmit {
            kind: stage.as_str(),
            empty: self.prompt_is_empty(),
            modal: self.ui.active_modal().is_some(),
        };
        for error in self.emit_generation_event("prompt_submit", event) {
            self.record_lua_error(error);
        }
    }

    fn dispatch_window_lua_keymap(&mut self, key: KeyEvent) -> Option<EventOutcome> {
        if self.ui.focused_overlay().is_some() {
            return None;
        }

        let result = self
            .ui
            .dispatch_event(smelt_edit::Event::Key(key), &mut self.lua.ui_callback());
        if matches!(result, smelt_edit::Status::Consumed) {
            self.flush_lua_callbacks();
            return Some(EventOutcome::Noop);
        }
        None
    }

    fn global_lua_keymap_route(&self, key: KeyEvent) -> GlobalLuaKeymapRoute {
        let plain_esc = matches!(key.code, KeyCode::Esc) && key.modifiers == KeyModifiers::NONE;
        if !plain_esc {
            return GlobalLuaKeymapRoute::Dispatch;
        }

        // Give a popup borrowing the focused input a chance to dismiss
        // before leaving the input's Vim insert mode.
        if self
            .ui
            .focus()
            .and_then(|win| self.ui.overlay_for_input(win))
            .is_some()
        {
            return GlobalLuaKeymapRoute::Dispatch;
        }
        if self.focused_pane() == Some(crate::app::AppFocus::Prompt)
            && self.prompt_escape_owned_by_vim()
        {
            return GlobalLuaKeymapRoute::ObservePrefix;
        }

        if matches!(
            self.focused_vim_mode(),
            Some(
                smelt_edit::VimMode::Insert
                    | smelt_edit::VimMode::Visual
                    | smelt_edit::VimMode::VisualLine
            )
        ) {
            return GlobalLuaKeymapRoute::Skip;
        }

        GlobalLuaKeymapRoute::Dispatch
    }

    /// A live chord owns its continuations. On a mismatch give the leaf its
    /// normal priority before the matcher retries shorter suffixes.
    fn dispatch_chord_or_leaf(
        &mut self,
        key: KeyEvent,
        leaf: fn(&mut Self, KeyEvent) -> Option<EventOutcome>,
    ) -> Option<EventOutcome> {
        self.expire_pending_keymap_chord();
        let Some(mut pending) = self.timers.pending_chord.take() else {
            return leaf(self, key);
        };
        if crate::keymap::chord_string(key).is_none() {
            return leaf(self, key).or(Some(EventOutcome::Noop));
        }
        pending.keys.push(key);
        let chain = self.keymap_chain();
        // The last key alone belongs to normal key dispatch, with its leaf
        // and Vim precedence.
        let matched = self
            .lua
            .shared()
            .keymaps()
            .match_chord(&chain.frames(), &pending.tokens())
            .filter(|matched| matched.skipped + 1 < pending.keys.len());
        let continuation = matched.as_ref().is_some_and(|m| m.skipped == 0);
        if !continuation {
            if let Some(outcome) = leaf(self, key) {
                return Some(outcome);
            }
            if key.code == KeyCode::Esc && key.modifiers == KeyModifiers::NONE
                || matches!(key.code, KeyCode::Char('c' | 'C'))
                    && key.modifiers == KeyModifiers::CONTROL
            {
                return Some(EventOutcome::Noop);
            }
        }
        let Some(matched) = matched else {
            pending.keys.pop();
            self.release_chord(pending);
            return None;
        };
        if matched.exact {
            let ctx = [(
                "vim_mode_at_chord_start",
                pending
                    .vim_mode_at_start
                    .map(|m| crate::lua::LuaVimMode::from(m).label().to_owned())
                    .unwrap_or_default(),
            )];
            if let Some(outcome) = self.run_lua_keymap(KeymapReach::All, &matched.sequence, &ctx) {
                return Some(outcome);
            }
        }
        if matched.longer {
            if matched.skipped != 0 {
                pending.keys.drain(..matched.skipped);
                pending.policy = self.chord_policy(pending.keys[0]);
            }
            self.timers.pending_chord = Some(pending);
            return Some(EventOutcome::Noop);
        }
        // An exact handler declined. Only the full chord went before the leaf.
        if continuation {
            leaf(self, key)
        } else {
            None
        }
    }

    /// Only flush window events for a bound key. Earlier motion events can
    /// change focus, so resolve the binding around focus again after delivery.
    pub(super) fn run_lua_keymap(
        &mut self,
        reach: KeymapReach,
        seq: &str,
        context: &[(&str, String)],
    ) -> Option<EventOutcome> {
        self.run_on_keymap_chain(reach, |lua, frames, action| {
            lua.run_keymap(frames, seq, context, action)
        })
    }

    fn run_on_keymap_chain(
        &mut self,
        reach: KeymapReach,
        run: impl FnOnce(
            &crate::lua::LuaExecution,
            &[crate::keymap::Frame<'_>],
            &mut dyn FnMut(usize, &str) -> Option<ScopeActionImpl>,
        ) -> KeymapResult,
    ) -> Option<EventOutcome> {
        self.deliver_window_events();
        let chain = self.keymap_chain().reach(reach);
        let mut native = None;
        let result = self.with_ui_lua(|lua| {
            run(lua, &chain.frames(), &mut |frame, name| {
                chain.action(frame, name, lua.shared(), |call| native = Some(call))
            })
        });
        self.flush_lua_callbacks();
        if let Some(call) = native {
            return Some(self.run_native_action(call));
        }
        (result == KeymapResult::Consumed).then_some(EventOutcome::Noop)
    }

    /// Run a single-key binding of the frames `reach` covers, without
    /// buffering a chord.
    fn dispatch_single_lua_keymap(&mut self, key: KeyEvent, reach: KeymapReach) -> bool {
        if self.global_lua_keymap_route(key) != GlobalLuaKeymapRoute::Dispatch {
            return false;
        }
        let Some(token) = crate::keymap::chord_string(key) else {
            return false;
        };
        let chain = self.keymap_chain().reach(reach);
        self.lua
            .shared()
            .keymaps()
            .has_binding(&chain.frames(), &token)
            && self.run_lua_keymap(reach, &token, &[]).is_some()
    }

    /// How long a chord that starts with `first` waits for its next key.
    pub(super) fn chord_policy(&self, first: KeyEvent) -> PendingChordPolicy {
        let first = crate::keymap::chord_string(first).unwrap_or_default();
        let timeout = self.lua.shared().keymaps().prefix_timeout(&first);
        match timeout {
            Some(ms) => PendingChordPolicy::Timed {
                expires_at: self.core.clock.instant_now()
                    + std::time::Duration::from_millis(ms.into()),
            },
            None => PendingChordPolicy::Sticky,
        }
    }

    /// Dispatch a key to the bindings of the frames `reach` covers, buffering
    /// multi-key chords.
    fn dispatch_lua_keymap(&mut self, key: KeyEvent, reach: KeymapReach) -> Option<EventOutcome> {
        let route = self.global_lua_keymap_route(key);
        if route == GlobalLuaKeymapRoute::Skip {
            return None;
        }
        let observe_prefix = route == GlobalLuaKeymapRoute::ObservePrefix;

        let token = crate::keymap::chord_string(key)?;
        let chain = self.keymap_chain().reach(reach);
        let frames = chain.frames();
        // Observe-only keys seed prefixes without stealing the local key action.
        if !observe_prefix && self.lua.shared().keymaps().has_binding(&frames, &token) {
            if let Some(outcome) = self.run_lua_keymap(reach, &token, &[]) {
                return Some(outcome);
            }
        }
        if !self.lua.shared().keymaps().has_longer(&frames, &token) {
            return None;
        }
        self.timers.pending_chord = Some(crate::app::PendingChord {
            policy: self.chord_policy(key),
            keys: vec![key],
            win: self.key_target(),
            vim_mode_at_start: self
                .prompt
                .input
                .vim_enabled(self.prompt_win())
                .then(|| self.prompt_win().vim_mode()),
        });
        (!observe_prefix).then_some(EventOutcome::Noop)
    }

    // ── Input dispatch ───────────────────────────────────────────────────

    /// Routes an event to everything before the prompt's own editing. Returns
    /// `None` when nothing took it.
    ///
    /// Dispatch priority: resize/mouse → pending
    /// prompt or transcript Vim input → window keys
    /// (`win:key`) → keymap scopes, the native `prompt` or `transcript` scope
    /// included, then global bindings → content
    /// focus.
    fn dispatch_before_prompt(&mut self, ev: &Event) -> Option<EventOutcome> {
        if let Event::Resize(w, h) = *ev {
            self.handle_resize(w, h);
            return Some(EventOutcome::Noop);
        }
        if let Event::Mouse(me) = *ev {
            return Some(self.handle_mouse(me));
        }
        if let Event::Key(k) = *ev {
            // Publish before dispatch: feedback raised by this very key must
            // arrive after the activity, not be dismissed by it.
            if k.code != KeyCode::Esc || k.modifiers != KeyModifiers::NONE {
                self.core.signals.emit_dyn(
                    "input_activity",
                    std::rc::Rc::new(smelt_core::signals::EventStub),
                );
            }
            if let Some(outcome) = self.dispatch_pending_vim(k) {
                return Some(outcome);
            }
            if let Some(outcome) = self.dispatch_chord_or_leaf(k, Self::dispatch_window_lua_keymap)
            {
                return Some(outcome);
            }
            // A broken chord can leave Vim waiting for this key.
            if let Some(outcome) = self.dispatch_pending_vim(k) {
                return Some(outcome);
            }
            if let Some(outcome) = self.dispatch_lua_keymap(k, KeymapReach::All) {
                return Some(outcome);
            }
        }
        if let Some(outcome) = self.return_to_prompt_for(ev) {
            return Some(outcome);
        }
        let editor = self.focused_editor();
        // A focused plugin editor takes every other key and paste.
        if editor.is_some() && matches!(ev, Event::Key(_) | Event::Paste(_)) {
            self.dispatch_editor_event(ev);
            return Some(EventOutcome::Noop);
        }
        if self.app_focus == crate::app::AppFocus::Content {
            return Some(match ev {
                Event::Key(key) => self.handle_transcript_key(*key),
                _ => EventOutcome::Noop,
            });
        }
        None
    }

    /// Give `key` to the focused Vim if it waits for the rest of a command.
    fn dispatch_pending_vim(&mut self, key: KeyEvent) -> Option<EventOutcome> {
        if self.editor_vim_owns_key(key) {
            self.dispatch_editor_event(&Event::Key(key));
            return Some(EventOutcome::Noop);
        }
        self.vim_pending_input_owns_key(key)
            .then(|| match self.app_focus {
                crate::app::AppFocus::Prompt => {
                    self.dispatch_prompt_event_to_input(Event::Key(key))
                }
                crate::app::AppFocus::Content => self.handle_transcript_key(key),
            })
    }

    /// The window that has the keyboard.
    pub(super) fn key_target(&self) -> smelt_edit::WinId {
        self.ui.focus().unwrap_or(match self.app_focus {
            crate::app::AppFocus::Prompt => crate::app::PROMPT_WIN,
            crate::app::AppFocus::Content => crate::app::TRANSCRIPT_WIN,
        })
    }

    /// Give up on a chord. Its window gets the keys held back from it: a
    /// program all of them, another one what was typed, while it has focus.
    pub(crate) fn release_chord(&mut self, pending: crate::app::PendingChord) {
        if self.shows_program(pending.win) {
            return self.send_program_keys(pending.win, &pending.keys);
        }
        for key in pending.keys {
            let typed = matches!(key.code, KeyCode::Char(_))
                && matches!(key.modifiers, KeyModifiers::NONE | KeyModifiers::SHIFT);
            if !typed || self.key_target() != pending.win {
                continue;
            }
            if self.focused_editor().is_some() {
                self.dispatch_editor_event(&Event::Key(key));
                continue;
            }
            match self.focused_pane() {
                Some(crate::app::AppFocus::Prompt) => {
                    self.dispatch_prompt_event_to_input(Event::Key(key));
                }
                Some(crate::app::AppFocus::Content) => {
                    self.handle_transcript_key(key);
                }
                None => {
                    self.dispatch_viewer_vim_key(pending.win, key);
                }
            }
        }
    }

    /// Without Vim, unhandled text on the transcript goes to the prompt.
    /// A conditional keymap can decline a printable key by returning false.
    fn return_to_prompt_for(&mut self, ev: &Event) -> Option<EventOutcome> {
        if self.focused_pane() != Some(crate::app::AppFocus::Content)
            || self.transcript_win().vim_enabled()
            || self.timers.pending_chord.is_some()
        {
            return None;
        }
        let types = match ev {
            Event::Paste(_) => true,
            Event::Key(key) => {
                matches!(key.code, KeyCode::Char(_))
                    && matches!(key.modifiers, KeyModifiers::NONE | KeyModifiers::SHIFT)
            }
            _ => false,
        };
        if !types {
            return None;
        }
        self.focus_window(crate::app::PROMPT_WIN);
        Some(self.dispatch_prompt_event_to_input(ev.clone()))
    }

    fn dispatch_event(&mut self, ev: Event) -> EventOutcome {
        if let Some(outcome) = self.dispatch_before_prompt(&ev) {
            return outcome;
        }
        if let Event::Key(KeyEvent {
            code: KeyCode::Esc, ..
        }) = ev
        {
            return self.handle_prompt_esc(ev);
        }
        self.dispatch_prompt_event_to_input(ev)
    }

    // ── Shared helpers ────────────────────────────────────────────────────

    /// Vim takes Esc while it has a mode or a pending key to leave. The
    /// bundled `esc_chord` plugin binds every other use of the key.
    fn handle_prompt_esc(&mut self, ev: Event) -> EventOutcome {
        if self.prompt_escape_owned_by_vim() {
            let now = self.core.clock.instant_now();
            self.apply_prompt_escape_to_input(ev, now);
        }
        EventOutcome::Noop
    }

    /// A count or operator the focused pane's Vim has pending takes the next
    /// plain key before keymap scopes.
    fn vim_pending_input_owns_key(&self, key: KeyEvent) -> bool {
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
        {
            return false;
        }
        match self.app_focus {
            crate::app::AppFocus::Prompt => self.prompt_vim_has_pending_input(),
            crate::app::AppFocus::Content => {
                let win = self.transcript_win();
                win.vim_enabled() && !win.vim_state().is_idle()
            }
        }
    }

    fn prompt_vim_has_pending_input(&self) -> bool {
        self.prompt_win().vim_has_pending_input()
    }

    fn dispatch_prompt_event_to_input(&mut self, ev: Event) -> EventOutcome {
        let now = self.core.clock.instant_now();
        let action = {
            let mut pctx = crate::input::prompt_ctx_mut(&mut self.ui);
            self.prompt
                .handle_event(&mut pctx, ev, true, &mut self.clipboard, now)
        };
        self.dispatch_input_action(action)
    }

    fn prompt_escape_owned_by_vim(&self) -> bool {
        if !self.prompt.input.vim_enabled(self.prompt_win()) {
            return false;
        }
        match self.prompt_win().vim_mode() {
            smelt_edit::VimMode::Insert
            | smelt_edit::VimMode::Visual
            | smelt_edit::VimMode::VisualLine => true,
            smelt_edit::VimMode::Normal => self.prompt_vim_has_pending_input(),
        }
    }

    fn apply_prompt_escape_to_input(&mut self, ev: Event, now: std::time::Instant) {
        let mut pctx = crate::input::prompt_ctx_mut(&mut self.ui);
        self.prompt
            .handle_event(&mut pctx, ev, false, &mut self.clipboard, now);
    }

    pub(super) fn dispatch_input_action(&mut self, action: InputAction) -> EventOutcome {
        match action {
            InputAction::Submit { text, cut, stage } => EventOutcome::Submit { text, cut, stage },
            InputAction::SubmitEmpty => {
                self.clear_prompt_prediction();
                self.act_in_session("continue the turn", Action::Continue);
                EventOutcome::Noop
            }
            InputAction::ViewImage => {
                let opened = self.view_image();
                self.notice_unless_opened(opened);
                EventOutcome::Noop
            }
            InputAction::CenterScroll => {
                self.prompt_win_mut().pending_recenter = true;
                EventOutcome::Noop
            }
            InputAction::PanColumns(d) => {
                self.pan_prompt_columns(d);
                EventOutcome::Noop
            }
            InputAction::NotifyError(msg) => {
                self.notify_error(msg);
                EventOutcome::Noop
            }
            InputAction::Redraw | InputAction::Noop => EventOutcome::Noop,
        }
    }

    /// View the image under the cursor of the focused prompt or transcript.
    /// Returns `false` without one.
    pub(super) fn view_image(&mut self) -> bool {
        self.run_on_keymap_chain(KeymapReach::Scoped, |lua, frames, resolve| {
            lua.run_action(frames, "view_image", resolve)
        })
        .is_some()
    }

    /// Open what is under the cursor of document `win`: a link, a file or an
    /// image. Returns `false` when there is nothing to open.
    pub(super) fn open_at_cursor(&mut self, win: smelt_edit::WinId) -> bool {
        let pos = self
            .ui
            .win(win)
            .and_then(|win| win.viewer_doc_cursor(self.ui.buf(win.buf)?));
        match pos.and_then(|pos| self.document_action_at(win, pos)) {
            Some(action) => self.dispatch_span_action(action),
            None => self.view_image(),
        }
    }

    fn pan_prompt_columns(&mut self, delta: isize) {
        let win_id = crate::app::PROMPT_WIN;
        if let Some(win) = self.ui.win_mut(win_id) {
            let viewport_cols = win.viewport.map(|v| v.columns.text_width).unwrap_or(0);
            win.pan_by_columns(delta, viewport_cols);
        }
    }

    pub(super) fn edit_in_editor(&mut self) {
        let text = self
            .prompt
            .input
            .labelled_text(crate::input::prompt_ctx_ref(&self.ui));
        if self.with_ui_lua(|lua| lua.call_editor("edit_prompt", text.as_str())) {
            return;
        }
        let req = match crate::input::editor::prepare(&text, self.core.env.runtime_dir()) {
            Ok(req) => req,
            Err(e) => {
                self.notify_error(format!("editor: {e}"));
                return;
            }
        };
        let status = self.run_editor(&req.program, &req.args);
        match crate::input::editor::finalize(req, status) {
            Ok(text) => {
                let mut pctx = crate::input::prompt_ctx_mut(&mut self.ui);
                self.prompt.input.replace_labelled_text(&mut pctx, &text);
            }
            Err(msg) => self.notify_error(msg),
        }
    }

    pub(crate) fn handle_resize(&mut self, w: u16, h: u16) {
        smelt_term::kitty::measure_cells();
        let width_changed = w != self.last_width;
        self.last_width = w;
        self.last_height = h;
        let _ = self
            .ui
            .dispatch_event(smelt_edit::Event::Resize(w, h), &mut |_, _, _| {});
        self.refresh_main_layout();
        if width_changed {
            self.ui.cancel_pointer_interaction();
        }
    }

    // ── Input processing (commands, settings, rewind, shell) ─────────────

    pub(super) fn prompt_command<'a>(&self, input: &'a str) -> Option<&'a str> {
        let trimmed = smelt_buffer::text::trim_whitespace(input);
        let is_from_paste = self.prompt.input.skip_shell_escape();
        let is_command = match smelt_core::commands::parse_command_line(trimmed) {
            smelt_core::commands::ParsedCommand::Slash { name, .. } => self.has_command_name(name),
            _ => {
                crate::commands::prompt_quit_alias(trimmed)
                    || (trimmed.starts_with('!') && !is_from_paste)
            }
        };
        is_command.then_some(trimmed)
    }

    // ── Tick ─────────────────────────────────────────────────────────────

    /// Viewport rows for the content pane. Uses the prompt's previous-frame rendered height
    /// so multi-line prompts don't cause scroll math to overshoot.
    pub(crate) fn viewport_rows_estimate(&self) -> u16 {
        self.layout.viewport_rows().max(1)
    }

    /// Close an overlay leaf and clean up its callback registrations.
    /// `Ui::win_close` cascades to overlay close when the leaf belongs to one.
    pub(crate) fn close_overlay_leaf(&mut self, win_id: smelt_edit::WinId) {
        self.prompt.placeholders.clear(win_id);
        self.scroll.cancel_window(win_id);
        let released = self.ui.win_close(win_id);
        self.release_lua_callbacks(released);
    }

    /// Close an overlay by id without assuming its first layout leaf is a window.
    pub(crate) fn close_overlay(&mut self, overlay_id: smelt_edit::OverlayId) {
        self.release_approval(smelt_edit::ModalOwner::Overlay(overlay_id));
        let released = self.ui.overlay_close_tree(overlay_id);
        self.release_lua_callbacks(released);
    }

    /// Close a window-owned decoration and clean up leaf Lua callbacks.
    pub(crate) fn close_decoration(&mut self, decoration_id: smelt_edit::DecorationId) {
        let released = self.ui.decoration_close_tree(decoration_id);
        self.release_lua_callbacks(released);
    }

    /// Tell an overlay that the user dismissed it, once, through the first
    /// listener. A layout can put arbitrary decorations before the window that
    /// owns the overlay's lifecycle.
    pub(crate) fn dismiss_overlay(&mut self, overlay_id: smelt_edit::OverlayId) {
        let Some(overlay) = self.ui.overlay(overlay_id) else {
            return;
        };
        let event = smelt_edit::WinEvent::Dismiss;
        let Some(target) = overlay
            .layout
            .leaves_in_order()
            .into_iter()
            .map(|p| smelt_edit::WinId(p.0))
            .find(|win| self.ui.has_win_event(*win, event))
        else {
            return;
        };
        self.ui.fire_win_event(
            target,
            event,
            smelt_edit::Payload::None,
            &mut self.lua.ui_callback(),
        );
        self.flush_lua_callbacks();
    }

    /// Whether the dialog on top is one that the agent waits for.
    pub(crate) fn modal_is_for_agent(&self) -> bool {
        self.ui.active_modal_is_for_agent()
    }

    /// Snap the transcript cursor to the nearest selectable cell, skipping gutters and padding.
    pub(crate) fn snap_transcript_cursor(&mut self) {
        let win_id = crate::app::TRANSCRIPT_WIN;
        let buf_id = self.transcript_win().buf;
        // Row-backed windows manage their own cursor; snapping the local cpos would
        // overwrite the document cursor via sync_from_cpos in resync.
        if self
            .ui
            .win(win_id)
            .is_some_and(|w| w.has_materialized_rows())
        {
            return;
        }
        let cpos = self.transcript_win().cpos();
        let rows: Vec<String> = self
            .ui
            .buf(buf_id)
            .map(|b| b.lines().to_vec())
            .unwrap_or_default();
        let snapped = self.snap_cpos_to_selectable(&rows, cpos);
        if snapped != cpos {
            self.transcript_win_mut().set_cpos(snapped);
            let viewport = self.viewport_rows_estimate();
            let (win, buf) = self.ui.win_and_buf_mut(win_id, buf_id);
            win.expect("transcript window")
                .resync(buf.expect("transcript buffer"), viewport);
        }
    }

    /// Orchestrates the per-key dispatch cascade when an overlay or modal is
    /// focused. Tiers fire in order; the first to return `Consumed` wins:
    ///
    /// - Tier 1: keymap on the focused leaf (`win:key`).
    /// - Tier 1b: stateful Vim input on the focused transient viewer.
    /// - Tier 2: Lua bindings of the focused window's, modal's and overlay's
    ///   keymap scopes, innermost first. Multi-key chords buffer here. Lists
    ///   navigate through their `list` scope here.
    /// - Tier 2b: global Lua bindings. Global Esc prefixes never hold back
    ///   the Esc that dismisses the surface.
    /// - Tier 3: vim viewer keys on the focused leaf.
    /// - Tier 4: per-window catch-all fallback (`win_set_key_fallback`), such
    ///   as the line editing of inputs.
    /// - Tier 5: modal dismiss for bare Esc / Ctrl-C.
    ///
    /// Putting Lua bindings above tier 4 lets a site-wide chord like `?` ->
    /// /help win over a dialog input's blanket printable-char fallback.
    /// Scoped bindings sit above global ones, so an open dialog's local intent
    /// (e.g. `Tab` cycles items) beats a site-wide binding of the same chord.
    pub(crate) fn run_key_cascade(&mut self, k: KeyEvent) -> smelt_edit::Status {
        use smelt_edit::Status;

        // Tier 1: pending chord or keymap on the focused leaf.
        if self
            .dispatch_chord_or_leaf(k, Self::dispatch_leaf_key)
            .is_some()
        {
            return Status::Consumed;
        }

        // Tier 1a: a count or operator pending in a plugin editor's Vim.
        if self.editor_vim_owns_key(k) {
            return self.dispatch_editor_event(&Event::Key(k));
        }

        // Tier 1b: explicit Visual mappings can override viewer defaults;
        // otherwise Visual/VisualLine mode and pending Normal-mode sequences
        // belong to Vim before container shortcuts.
        let stateful_dispatch = self.dispatch_stateful_transient_viewer_key(k);
        let (vim_dispatched_for, global_keymap_checked) = match stateful_dispatch {
            StatefulViewerKeyDispatch::Consumed => return Status::Consumed,
            StatefulViewerKeyDispatch::Passthrough {
                vim_dispatched_for,
                global_keymap_checked,
            } => (Some(vim_dispatched_for), global_keymap_checked),
            StatefulViewerKeyDispatch::NotApplicable => (None, false),
        };

        // Global Esc prefixes must not hold a modal's dismissal key. Visual
        // mode already checked explicit global remaps before calling Vim.
        let local_only = global_keymap_checked || k.code == KeyCode::Esc;
        let reach = if local_only {
            KeymapReach::Scoped
        } else {
            KeymapReach::All
        };
        if self.dispatch_lua_keymap(k, reach).is_some() {
            return Status::Consumed;
        }
        if !global_keymap_checked
            && k.code == KeyCode::Esc
            && self.dispatch_single_lua_keymap(k, KeymapReach::Global)
        {
            return Status::Consumed;
        }

        // Tier 2c: a plugin editor's Vim and typing.
        if matches!(self.dispatch_editor_event(&Event::Key(k)), Status::Consumed) {
            return Status::Consumed;
        }

        // Tier 3: viewer fallbacks for the focused transient leaf. A key that
        // already passed through stateful Vim skips the Vim engine here so each
        // terminal key is evaluated by Vim at most once.
        if vim_dispatched_for.is_none_or(|win| self.ui.focus() != Some(win))
            && self.dispatch_transient_viewer_key(k)
        {
            return Status::Consumed;
        }

        // Tier 4: per-window catch-all fallback (dialog inputs, etc.).
        if matches!(
            self.ui
                .dispatch_key_fallback(k.code, k.modifiers, &mut self.lua.ui_callback()),
            Status::Consumed
        ) {
            return Status::Consumed;
        }

        // Tier 5: bare Esc / Ctrl-C dismisses the active modal.
        let mut listeners = Vec::new();
        let Some((owner, mut handled)) =
            self.ui
                .dismiss_modal_for_chord(k.code, k.modifiers, &mut |handle, win, _| {
                    listeners.push((handle, win));
                })
        else {
            return Status::Ignored;
        };
        // Run after releasing the UI borrow, before deciding whether to close.
        for (handle, win) in listeners {
            handled |= self.invoke_lua_callback(handle, win, &smelt_edit::Payload::None);
        }
        self.flush_lua_callbacks();
        if let (smelt_edit::ModalOwner::Overlay(overlay), false) = (owner, handled) {
            self.close_overlay(overlay);
        }
        Status::Consumed
    }

    /// Run the focused leaf's keymap for `k`.
    fn dispatch_leaf_key(&mut self, k: KeyEvent) -> Option<EventOutcome> {
        matches!(
            self.ui
                .dispatch_key(k.code, k.modifiers, &mut self.lua.ui_callback()),
            smelt_edit::Status::Consumed
        )
        .then_some(EventOutcome::Noop)
    }

    pub(crate) fn run_paste_fallback(&mut self, content: String) -> smelt_edit::Status {
        if self.focused_editor().is_some() {
            return self.dispatch_editor_event(&Event::Paste(content));
        }
        self.ui
            .dispatch_paste_fallback(content, &mut self.lua.ui_callback())
    }

    fn dispatch_stateful_transient_viewer_key(&mut self, k: KeyEvent) -> StatefulViewerKeyDispatch {
        let Some(win_id) = self.ui.focus() else {
            return StatefulViewerKeyDispatch::NotApplicable;
        };
        if self.ui.overlay_for_leaf(win_id).is_none() && self.ui.focused_modal().is_none() {
            return StatefulViewerKeyDispatch::NotApplicable;
        }
        let Some(win) = self.ui.win(win_id) else {
            return StatefulViewerKeyDispatch::NotApplicable;
        };
        if !win.vim_enabled() || !win.surface().is_readonly_text() {
            return StatefulViewerKeyDispatch::NotApplicable;
        }
        let visual = match win.vim_mode() {
            smelt_edit::VimMode::Visual | smelt_edit::VimMode::VisualLine => true,
            smelt_edit::VimMode::Normal if !win.vim_state().is_idle() => false,
            smelt_edit::VimMode::Normal | smelt_edit::VimMode::Insert => {
                return StatefulViewerKeyDispatch::NotApplicable;
            }
        };

        // Only global bindings beat Vim here; scoped keys sit below it.
        if visual && self.dispatch_lua_keymap(k, KeymapReach::Global).is_some() {
            return StatefulViewerKeyDispatch::Consumed;
        }
        if matches!(
            self.dispatch_viewer_vim_key(win_id, k),
            smelt_edit::Status::Consumed
        ) {
            StatefulViewerKeyDispatch::Consumed
        } else {
            StatefulViewerKeyDispatch::Passthrough {
                vim_dispatched_for: win_id,
                global_keymap_checked: visual,
            }
        }
    }

    /// Transient-focus key cascade tier 3. Wraps the shared
    /// [`Self::dispatch_viewer_vim_key`] with two gates:
    ///   * Insert-mode skip - typing inside an editable leaf must not bubble
    ///     navigation keys here.
    ///   * Esc-in-idle-Normal falls through so the modal-dismiss tier (5)
    ///     can close the surface; Visual / pending-sequence Esc stays with vim.
    pub(crate) fn dispatch_transient_viewer_key(&mut self, k: KeyEvent) -> bool {
        let win = match self.ui.focus() {
            Some(w) => w,
            None => return false,
        };
        let (vim_enabled, vim_mode, vim_idle) = match self.ui.win(win) {
            Some(w) => (w.vim_enabled(), w.vim_mode(), w.vim_state().is_idle()),
            None => return false,
        };
        let in_insert = vim_enabled && vim_mode == smelt_edit::VimMode::Insert;
        let insert_escape =
            in_insert && k.code == KeyCode::Esc && k.modifiers == KeyModifiers::NONE;
        if in_insert && !insert_escape {
            return false;
        }
        if k.code == KeyCode::Esc
            && vim_enabled
            && vim_mode == smelt_edit::VimMode::Normal
            && vim_idle
        {
            return false;
        }
        matches!(
            self.dispatch_viewer_vim_key(win, k),
            smelt_edit::Status::Consumed
        )
    }

    fn viewer_key_context(
        &self,
        win_id: smelt_edit::WinId,
    ) -> Option<(smelt_edit::BufId, u16, bool)> {
        let win = self.ui.win(win_id)?;
        let viewport_rows = win.viewport.map(|v| v.rect.height).unwrap_or(0);
        if viewport_rows == 0 {
            return None;
        }
        let buf_id = win.buf;
        if self.ui.buf(buf_id)?.lines().is_empty() {
            return None;
        }
        Some((
            buf_id,
            viewport_rows,
            win.vim_enabled() && win.surface().is_readonly_text(),
        ))
    }

    /// [`Self::viewer_key_context`] for a key that acts on the cursor, which
    /// first catches up with a tail the window follows. The transcript places
    /// its own cursor.
    fn viewer_cursor_context(
        &mut self,
        win_id: smelt_edit::WinId,
    ) -> Option<(smelt_edit::BufId, u16, bool)> {
        let context = self.viewer_key_context(win_id)?;
        if win_id != crate::app::TRANSCRIPT_WIN {
            if let (Some(win), Some(buf)) = self.ui.win_and_buf_mut(win_id, context.0) {
                win.catch_up_with_tail(buf, context.1);
            }
        }
        Some(context)
    }

    pub(super) fn dispatch_viewer_vim_key(
        &mut self,
        win_id: smelt_edit::WinId,
        k: KeyEvent,
    ) -> smelt_edit::Status {
        use smelt_edit::Status;
        let Some((buf_id, _, uses_vim)) = self.viewer_cursor_context(win_id) else {
            return Status::Ignored;
        };
        if !uses_vim {
            return Status::Ignored;
        }

        match self
            .ui
            .win_mut(win_id)
            .expect("viewer window")
            .handle_viewer_key(k)
        {
            smelt_edit::DocumentKeyResult::Command(command) => {
                self.execute_viewer_command(win_id, buf_id, command)
            }
            smelt_edit::DocumentKeyResult::Consumed => Status::Consumed,
            smelt_edit::DocumentKeyResult::Passthrough => Status::Ignored,
        }
    }

    /// Walk the jump list of the viewer window `win_id` as `Ctrl-O`, `Ctrl-I`
    /// or `''` would. Returns whether the cursor moved.
    pub(crate) fn jump_viewer(
        &mut self,
        win_id: smelt_edit::WinId,
        jump: smelt_edit::JumpMove,
    ) -> bool {
        use smelt_edit::DocumentCommand;

        let Some((buf_id, ..)) = self.viewer_cursor_context(win_id) else {
            return false;
        };
        if win_id == crate::app::TRANSCRIPT_WIN {
            return self.jump_in_transcript(jump);
        }
        let (win, buf) = self.ui.win_and_buf_mut(win_id, buf_id);
        let (Some(win), Some(buf)) = (win, buf) else {
            return false;
        };
        let Some(command) = win.resolve_viewer_jump(buf, DocumentCommand::Jump(jump)) else {
            return false;
        };
        self.execute_viewer_command(win_id, buf_id, command);
        true
    }

    /// Leave the cursor of the viewer window `win_id` in its jump list, before
    /// a host-driven move such as a reveal.
    pub(crate) fn record_viewer_jump(&mut self, win_id: smelt_edit::WinId) {
        if win_id == crate::app::TRANSCRIPT_WIN {
            self.record_transcript_jump();
            return;
        }
        let Some(win) = self.ui.win(win_id) else {
            return;
        };
        let Some(buf) = self.ui.buf(win.buf) else {
            return;
        };
        let Some(from) = win.viewer_doc_cursor(buf) else {
            return;
        };
        if let Some(win) = self.ui.win_mut(win_id) {
            win.record_jump(from);
        }
    }

    /// Move the focused transcript cursor as the vim block motion `[`/`]` plus
    /// kind key would. Returns whether the transcript took the motion.
    pub(crate) fn move_transcript_block(
        &mut self,
        motion: smelt_edit::BlockMotion,
        count: usize,
    ) -> bool {
        use smelt_edit::{DocumentCommand, Motion};

        let win_id = crate::app::TRANSCRIPT_WIN;
        if self.app_focus != crate::app::AppFocus::Content {
            return false;
        }
        let Some((buf_id, ..)) = self.viewer_cursor_context(win_id) else {
            return false;
        };
        self.execute_viewer_command(
            win_id,
            buf_id,
            DocumentCommand::Move {
                motion: Motion::Block(motion),
                count: Some(count),
            },
        );
        true
    }

    fn execute_viewer_command(
        &mut self,
        win_id: smelt_edit::WinId,
        buf_id: smelt_edit::BufId,
        command: smelt_edit::DocumentCommand,
    ) -> smelt_edit::Status {
        use smelt_edit::{DocumentCommand, Status};

        if matches!(command, DocumentCommand::OpenAction) {
            let opened = self.open_at_cursor(win_id);
            self.notice_unless_opened(opened);
            return Status::Consumed;
        }

        let (command, register) = {
            let (win, buf) = self.ui.win_and_buf_mut(win_id, buf_id);
            let (Some(win), Some(buf)) = (win, buf) else {
                return Status::Ignored;
            };
            let register = win.take_viewer_register();
            // The transcript keeps a jump list of its own.
            let resolved = match win_id {
                crate::app::TRANSCRIPT_WIN => Some(command),
                _ => win.resolve_viewer_jump(buf, command),
            };
            match resolved {
                Some(command) => (command, register),
                None => return Status::Consumed,
            }
        };
        match command {
            DocumentCommand::Jump(jump) => {
                self.jump_in_transcript(jump);
                return Status::Consumed;
            }
            DocumentCommand::SetMark(name) => {
                self.set_transcript_mark(name);
                return Status::Consumed;
            }
            _ if win_id == crate::app::TRANSCRIPT_WIN && command.is_jump() => {
                self.record_transcript_jump();
            }
            _ => {}
        }
        if self.command_waits(win_id, command, register) {
            return Status::Consumed;
        }
        self.run_viewer_command(win_id, command, register);
        Status::Consumed
    }

    /// Runs `command` in the viewer window `win_id`, which takes what it yanks
    /// to `register`.
    pub(super) fn run_viewer_command(
        &mut self,
        win_id: smelt_edit::WinId,
        command: smelt_edit::DocumentCommand,
        register: Option<char>,
    ) {
        let Some((buf_id, viewport_rows, _)) = self.viewer_key_context(win_id) else {
            return;
        };
        let now = self.core.clock.instant_now();
        let copied = if self.win_uses_document_view(win_id) {
            self.execute_document_view_command_for_win(
                win_id,
                command,
                register,
                viewport_rows,
                now,
            )
        } else {
            let (win, buf) = self.ui.win_and_buf_mut(win_id, buf_id);
            let win = win.expect("window");
            let buf = buf.expect("buffer");
            win.execute_buffer_viewer_command(buf, command, viewport_rows)
                .map(|range| {
                    win.set_byte_yank_flash(range.clone(), now);
                    buf.copy_range(range)
                })
        };
        if let Some(out) = copied {
            self.yank_to_register(out, register);
        }
    }

    /// Put a viewer yank in the register `"` named: a named register keeps
    /// the system clipboard as it was, `"_` drops the text, and any other
    /// register goes to the clipboard.
    fn yank_to_register(&mut self, out: smelt_edit::CopyOutput, register: Option<char>) {
        match register {
            Some('_') => {}
            Some(name) if name.is_ascii_alphabetic() => {
                let ring = &mut self.clipboard.kill_ring;
                ring.store(name, out.kill_ring, false);
                let (text, linewise) = ring
                    .register(name)
                    .map(|(text, linewise)| (text.clone(), linewise))
                    .unwrap_or_default();
                ring.set_with_linewise(text, linewise);
            }
            _ => {
                self.clipboard
                    .kill_ring
                    .store('0', out.kill_ring.clone(), false);
                self.yank_to_clipboard(out);
            }
        }
    }

    fn notice_unless_opened(&mut self, opened: bool) {
        if opened {
            return;
        }
        self.record_notice(
            smelt_core::messages::MessageKind::Info,
            "actions".into(),
            "nothing to open under cursor".into(),
        );
    }

    /// Returns `false` when `action` has nothing to open.
    pub(super) fn dispatch_span_action(&mut self, action: smelt_core::buffer::SpanAction) -> bool {
        use smelt_core::buffer::SpanAction;
        let (result, fallback_text) = match action {
            SpanAction::ViewImage(_) => return self.view_image(),
            SpanAction::OpenUrl(url) => {
                let result =
                    smelt_core::opener::open_url_if_available_in(&url, &self.core.env.cwd());
                (result, url)
            }
            SpanAction::OpenFile { path, line, col } => {
                if path.to_str().is_some_and(|p| {
                    self.with_ui_lua(|lua| lua.call_editor("open_link", (p, line, col)))
                }) {
                    return true;
                }
                let location = match (line, col) {
                    (Some(row), Some(column)) => format!("{}:{row}:{column}", path.display()),
                    (Some(row), _) => format!("{}:{row}", path.display()),
                    _ => path.display().to_string(),
                };
                (
                    smelt_core::opener::OpenResult::Unavailable("cannot open file"),
                    location,
                )
            }
        };

        match result {
            smelt_core::opener::OpenResult::Opened => {}
            smelt_core::opener::OpenResult::Unavailable(reason) => {
                self.record_action_open_fallback(reason, &fallback_text);
            }
            smelt_core::opener::OpenResult::Failed(err) => {
                self.record_action_open_fallback(&err, &fallback_text);
            }
        }
        true
    }

    fn record_action_open_fallback(&mut self, reason: &str, text: &str) {
        use smelt_core::messages::MessageKind;

        let body = match self.clipboard.write(text) {
            Ok(()) => {
                self.clipboard
                    .kill_ring
                    .record_clipboard_write(text.to_string());
                format!("{reason}: copied {text} to clipboard")
            }
            Err(err) => format!("{reason}: could not copy ({err}); open {text} manually"),
        };
        self.record_notice(MessageKind::Warning, "actions".into(), body);
    }

    /// Run text action `action` of the `viewer` scope on window `win_id`:
    /// motion, selection, page motion and copy. Editing actions do nothing.
    pub(super) fn run_viewer_action(
        &mut self,
        win_id: smelt_edit::WinId,
        action: crate::keymap::TextAction,
    ) -> smelt_edit::Status {
        use crate::keymap::TextAction;
        use smelt_edit::text::{next_grapheme_boundary, prev_grapheme_boundary, CharClass};
        use smelt_edit::{DocumentCommand, Motion, Status, WordTo};

        let Some((buf_id, viewport_rows, uses_vim)) = self.viewer_cursor_context(win_id) else {
            return Status::Ignored;
        };
        let extending = matches!(
            action,
            TextAction::SelectLeft
                | TextAction::SelectRight
                | TextAction::SelectUp
                | TextAction::SelectDown
                | TextAction::SelectStartOfLine
                | TextAction::SelectEndOfLine
                | TextAction::SelectWordForward
                | TextAction::SelectWordBackward
        );
        let move_command = |motion| DocumentCommand::Move {
            motion,
            count: None,
        };
        let command = match action {
            // One character left or right, across line ends.
            TextAction::MoveLeft
            | TextAction::SelectLeft
            | TextAction::MoveRight
            | TextAction::SelectRight => None,
            TextAction::MoveUp | TextAction::SelectUp => Some(DocumentCommand::MoveRows(-1)),
            TextAction::MoveDown | TextAction::SelectDown => Some(DocumentCommand::MoveRows(1)),
            TextAction::MoveWordForward | TextAction::SelectWordForward => {
                Some(move_command(Motion::Word(WordTo::Next, CharClass::Word)))
            }
            TextAction::MoveWordBackward | TextAction::SelectWordBackward => {
                Some(move_command(Motion::Word(WordTo::Prev, CharClass::Word)))
            }
            TextAction::PageUp => Some(DocumentCommand::PageRows(-1)),
            TextAction::PageDown => Some(DocumentCommand::PageRows(1)),
            TextAction::HalfPageUp => Some(DocumentCommand::HalfPageRows(-1)),
            TextAction::HalfPageDown => Some(DocumentCommand::HalfPageRows(1)),
            TextAction::ScrollLineUp => Some(DocumentCommand::ScrollRows(-1)),
            TextAction::ScrollLineDown => Some(DocumentCommand::ScrollRows(1)),
            TextAction::MoveStartOfBuffer => Some(move_command(Motion::BufferStart)),
            TextAction::MoveEndOfBuffer => Some(move_command(Motion::BufferEnd)),
            TextAction::MoveStartOfLine | TextAction::SelectStartOfLine => {
                Some(move_command(Motion::LineStart))
            }
            TextAction::MoveEndOfLine | TextAction::SelectEndOfLine => {
                Some(move_command(Motion::LineEnd))
            }
            TextAction::CopySelection => Some(DocumentCommand::YankSelection),
            _ => return Status::Ignored,
        };

        let selecting = self
            .ui
            .win(win_id)
            .is_some_and(|win| win.selection_active());
        if action == TextAction::CopySelection && !selecting {
            return Status::Consumed;
        }
        if extending && !selecting {
            self.execute_viewer_command(win_id, buf_id, DocumentCommand::StartVisual);
        } else if !extending && !uses_vim && action != TextAction::CopySelection {
            self.execute_viewer_command(win_id, buf_id, DocumentCommand::ClearSelection);
        }
        if let Some(command) = command {
            return self.execute_viewer_command(win_id, buf_id, command);
        }

        let (Some(win), Some(buf)) = self.ui.win_and_buf_mut(win_id, buf_id) else {
            return Status::Ignored;
        };
        let text = buf.text();
        let step = if matches!(action, TextAction::MoveLeft | TextAction::SelectLeft) {
            prev_grapheme_boundary
        } else {
            next_grapheme_boundary
        };
        win.set_cpos(step(&text, win.cpos()));
        win.set_curswant(None);
        win.resync(buf, viewport_rows);
        Status::Consumed
    }
}

#[cfg(test)]
mod tests;
