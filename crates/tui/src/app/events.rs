use crate::app::{
    EventOutcome, PendingChordPolicy, PromptWorkState, QueueStage, QueuedInput, TuiApp,
};
use smelt_harness::session_host::schedule;

use crate::app::agent::TurnStart;
use crate::app::lua_bridge::KeymapReach;
use crate::input::{Action, PromptSubmission};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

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
        vim_dispatched_for: crate::smelt_edit::WinId,
        global_keymap_checked: bool,
    },
}

impl TuiApp {
    // ── Terminal event dispatch ───────────────────────────────────────────

    /// Dispatch `ev`, one of a batch of terminal events handled before the
    /// next frame. An earlier event of the batch may have left a transcript
    /// projection to a target pending, such as the cursor move of `G`; it is
    /// resolved first, so `ev` reads the cursor and view it produced.
    /// A projection that waits on a window load stays pending, and navigation
    /// continues from its target instead. Returns `true` if the app should quit.
    pub(crate) fn dispatch_batched_terminal_event<W: std::io::Write>(
        &mut self,
        ev: Event,
        out: &mut W,
    ) -> bool {
        if self
            .conversation
            .transcript()
            .has_pending_target_projection()
        {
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

        if !matches!(ev, Event::Mouse(_)) {
            self.scroll.cancel();
        }
        if matches!(ev, Event::FocusGained | Event::FocusLost) {
            let focused = matches!(ev, Event::FocusGained);
            self.set_terminal_focus(focused);
            if !focused {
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

        if self.send_to_program(&ev) {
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
                    if matches!(
                        self.run_paste_fallback(data),
                        crate::smelt_edit::Status::Consumed
                    ) {
                        self.flush_lua_callbacks();
                    }
                    return false;
                }
                let Event::Key(k) = ev else { unreachable!() };
                if matches!(self.run_key_cascade(k), crate::smelt_edit::Status::Consumed) {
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

        if self.overlays.execution_is_running()
            && matches!(
                ev,
                Event::Key(KeyEvent {
                    code: KeyCode::Char('c'),
                    modifiers: KeyModifiers::CONTROL,
                    ..
                })
            )
        {
            self.overlays.cancel_execution();
            return false;
        }

        // Background tasks can ask questions even between turns.
        if matches!(ev, Event::Key(_) | Event::Paste(_)) {
            self.timers.last_keypress = Some(self.core.clock.instant_now());
        }
        let outcome = self.dispatch_event(ev);

        // Notify Lua subscribers if the prompt buffer changed (drives filter-as-you-type pickers).
        self.emit_prompt_text_changed_if_dirty();
        self.emit_split_resizes();

        let redraw = self.apply_event_outcome(outcome);
        self.save_deferred_session_batch_if_ready();
        redraw
    }

    pub(super) fn apply_event_outcome(&mut self, outcome: EventOutcome) -> bool {
        match outcome {
            EventOutcome::Noop => false,
            EventOutcome::Quit => {
                self.request_quit(None);
                self.discard_turn(crate::app::TurnEnd::Cancelled);
                true
            }
            EventOutcome::CancelAgent => {
                if self.act_elsewhere("cancel the turn", smelt_control::Action::Cancel) {
                    return false;
                }
                protocol::log::entry(
                    protocol::log::Level::Info,
                    "agent_stop",
                    &serde_json::json!({
                        "reason": "user_cancel",
                    }),
                );
                self.discard_turn(crate::app::TurnEnd::Cancelled);
                false
            }
            EventOutcome::InterruptWithQueued => {
                self.interrupt_with_next_queued();
                false
            }
            EventOutcome::ContinueTurn => {
                let sent_at_ms = protocol::clock::unix_time_ms(self.core.clock.as_ref());
                self.begin_agent_turn("", protocol::Content::text(""), sent_at_ms);
                false
            }
            EventOutcome::Submit {
                submission,
                cut,
                stage,
            } => {
                if self.viewer().is_some() {
                    self.submit_to_session(submission, cut, stage);
                    return self.quit_is_pending();
                }
                if self.prompt_work_state() == PromptWorkState::Idle {
                    let text = submission.content.text_content();
                    let starts_turn =
                        !submission.content.is_empty() && self.prompt_command(&text).is_none();
                    if !(starts_turn && self.wait_for_mcp_tools()) {
                        return self.submit_now(submission, cut);
                    }
                }
                let outcome = self.submit_while_busy(submission, cut, stage);
                self.apply_event_outcome(outcome)
            }
        }
    }

    /// Runs the submitted command or starts a turn with the submission.
    /// Returns whether the app quits.
    fn submit_now(
        &mut self,
        mut submission: PromptSubmission,
        cut: crate::input::PromptCut,
    ) -> bool {
        let sent_at_ms = protocol::clock::unix_time_ms(self.core.clock.as_ref());
        self.clear_prompt_prediction();
        let text = submission.content.text_content().into_owned();
        let has_images = submission.content.image_count() > 0;
        if text.is_empty() && !has_images {
            let outcome = self.handle_empty_submit();
            return self.apply_event_outcome(outcome);
        }
        let accepted = if let Some(line) = self.prompt_command(&text) {
            self.commit_prompt_submission(cut);
            self.run_prompt_command(line, sent_at_ms);
            false
        } else {
            let placement = submission
                .replay
                .as_ref()
                .map(crate::input::PromptReplay::image_placement);
            let replay = submission
                .replay
                .take()
                .unwrap_or_else(|| crate::input::PromptReplay {
                    source: submission.display.clone(),
                    attachments: Vec::new(),
                    image_indices: Vec::new(),
                });
            match self.begin_agent_turn_from(
                &submission.display,
                submission.content,
                sent_at_ms,
                super::queue::InputSource::Prompt(placement),
            ) {
                TurnStart::Started => {
                    self.commit_prompt_submission(cut);
                    true
                }
                TurnStart::Pending => {
                    let recovery = self.prompt.prepare_submission_recovery(
                        crate::input::prompt_ctx_ref(&self.ui),
                        &cut,
                        replay,
                    );
                    self.commit_prompt_submission(cut);
                    self.preserve_pending_prompt_submission(recovery);
                    true
                }
                TurnStart::Rejected(_) => false,
            }
        };
        if self.quit_is_pending() {
            return true;
        }
        if !has_images || !text.trim().is_empty() {
            self.remember_prompt(text);
        }
        if accepted {
            self.emit_prompt_submit(None);
        }
        false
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
    pub(super) fn emit_prompt_submit(&mut self, queued: Option<QueueStage>) {
        let event = smelt_core::signals::PromptSubmit {
            kind: queued.map_or("send", QueueStage::as_str),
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

        let result = self.ui.dispatch_event(
            crate::smelt_edit::Event::Key(key),
            &mut self.lua.ui_callback(),
        );
        if matches!(result, crate::smelt_edit::Status::Consumed) {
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
                crate::smelt_edit::VimMode::Insert
                    | crate::smelt_edit::VimMode::Visual
                    | crate::smelt_edit::VimMode::VisualLine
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
        if crate::lua::chord_string(key).is_none() {
            return leaf(self, key).or(Some(EventOutcome::Noop));
        }
        pending.keys.push(key);
        let chain = self.keymap_chain();
        // The last key alone belongs to normal key dispatch, with its leaf
        // and Vim precedence.
        let matched = self
            .lua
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
        let matched = matched?;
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
            &smelt_core::lua::runtime::LuaExecution,
            &[smelt_core::lua::keymaps::Frame<'_>],
            &mut dyn FnMut(usize, &str) -> Option<smelt_core::lua::runtime::ScopeActionImpl>,
        ) -> smelt_core::lua::runtime::KeymapResult,
    ) -> Option<EventOutcome> {
        self.deliver_window_events();
        let chain = self.keymap_chain().reach(reach);
        let lua = self.lua.execution();
        let mut native = None;
        let result = crate::lua::scope_app(self, || {
            run(&lua, &chain.frames(), &mut |frame, name| {
                chain.action(frame, name, &lua.shared().core, |call| native = Some(call))
            })
        });
        self.flush_lua_callbacks();
        if let Some(call) = native {
            return Some(self.run_native_action(call));
        }
        (result == smelt_core::lua::runtime::KeymapResult::Consumed).then_some(EventOutcome::Noop)
    }

    /// Run a single-key binding of the frames `reach` covers, without
    /// buffering a chord.
    fn dispatch_single_lua_keymap(&mut self, key: KeyEvent, reach: KeymapReach) -> bool {
        if self.global_lua_keymap_route(key) != GlobalLuaKeymapRoute::Dispatch {
            return false;
        }
        let Some(token) = crate::lua::chord_string(key) else {
            return false;
        };
        let chain = self.keymap_chain().reach(reach);
        self.lua.chord_has_binding(&chain.frames(), &token)
            && self.run_lua_keymap(reach, &token, &[]).is_some()
    }

    /// How long a chord that starts with `first` waits for its next key.
    pub(super) fn chord_policy(&self, first: KeyEvent) -> PendingChordPolicy {
        let first = crate::lua::chord_string(first).unwrap_or_default();
        let timeout = self
            .lua
            .core_shared()
            .keymaps
            .lock()
            .ok()
            .and_then(|map| map.prefix_timeout(&first));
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

        let token = crate::lua::chord_string(key)?;
        let chain = self.keymap_chain().reach(reach);
        let frames = chain.frames();
        // Observe-only keys seed prefixes without stealing the local key action.
        if !observe_prefix && self.lua.chord_has_binding(&frames, &token) {
            if let Some(outcome) = self.run_lua_keymap(reach, &token, &[]) {
                return Some(outcome);
            }
        }
        if !self.lua.chord_has_longer(&frames, &token) {
            return None;
        }
        self.timers.pending_chord = Some(crate::app::PendingChord {
            policy: self.chord_policy(key),
            keys: vec![key],
            program: None,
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
            if self.editor_vim_owns_key(k) {
                self.dispatch_editor_event(ev);
                return Some(EventOutcome::Noop);
            }
            if self.vim_pending_input_owns_key(k) {
                return Some(match self.app_focus {
                    crate::app::AppFocus::Prompt => {
                        self.dispatch_prompt_event_to_input(Event::Key(k))
                    }
                    crate::app::AppFocus::Content => self.handle_event_app_history(&Event::Key(k)),
                });
            }
            if let Some(outcome) = self.dispatch_chord_or_leaf(k, Self::dispatch_window_lua_keymap)
            {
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
            return Some(self.handle_event_app_history(ev));
        }
        None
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

    /// Runs the submitted command or queues the submission for `target`.
    fn submit_while_busy(
        &mut self,
        submission: PromptSubmission,
        cut: crate::input::PromptCut,
        target: QueueStage,
    ) -> EventOutcome {
        let sent_at_ms = protocol::clock::unix_time_ms(self.core.clock.as_ref());
        self.clear_prompt_prediction();
        let text = submission.content.text_content().into_owned();
        if self.prompt_work_state() == PromptWorkState::Paused
            && submission.content.image_count() == 0
        {
            if let Some(line) = self.prompt_command(&text) {
                self.commit_prompt_submission(cut);
                self.run_prompt_command(line, sent_at_ms);
                if self.quit_is_pending() {
                    return EventOutcome::Quit;
                }
                self.remember_prompt(text);
                return EventOutcome::Noop;
            }
            self.remember_prompt(text);
        } else if submission.content.image_count() == 0 {
            if let Some(outcome) = self.try_command_while_running(
                smelt_buffer::text::trim_whitespace(&text),
                target,
                sent_at_ms,
            ) {
                self.commit_prompt_submission(cut);
                return outcome;
            }
        }
        if submission.content.is_empty() {
            return EventOutcome::Noop;
        }
        if schedule::enqueue(
            self,
            target,
            QueuedInput::from_prompt(submission, sent_at_ms),
        ) {
            self.commit_prompt_submission(cut);
            self.emit_prompt_submit(Some(target));
        }
        EventOutcome::Noop
    }

    fn handle_empty_submit(&mut self) -> EventOutcome {
        if self.act_elsewhere("continue the turn", smelt_control::Action::Continue) {
            return EventOutcome::Noop;
        }
        if self.queue().has_waiting() {
            self.conversation.runtime.turns.queue_released();
        }
        match self.prompt_work_state() {
            PromptWorkState::TurnActive => {
                self.clear_prompt_prediction();
                if self.queue().has_request() {
                    return self.send_queued_request_now();
                }
                if self.queue().front_turn_is_request() {
                    self.promote_next_queued_turn_to_request();
                }
                return EventOutcome::Noop;
            }
            PromptWorkState::BackgroundBusy => {
                self.clear_prompt_prediction();
                if self.only_native_work_is_busy() {
                    self.start_next_queued_input();
                }
                return EventOutcome::Noop;
            }
            PromptWorkState::Paused => {
                self.resume_paused_turn(None);
                return EventOutcome::Noop;
            }
            PromptWorkState::Idle => {}
        }

        if self.queue().has_waiting() {
            self.start_next_queued_input_if_idle();
            return EventOutcome::Noop;
        }

        if self.can_continue_turn() {
            EventOutcome::ContinueTurn
        } else {
            EventOutcome::Noop
        }
    }

    /// Gets the next steer to the agent now. The commands and agents the turn
    /// waits for go on in the background. With none, the turn is interrupted,
    /// unless the agent is about to read the steer anyway.
    fn send_queued_request_now(&mut self) -> EventOutcome {
        let steer = self.queue().request_ids().next();
        let moved = self.core.detach_foreground();
        let nothing_blocks = self.conversation.active().is_some_and(|turn| {
            !turn.pending.is_empty()
                && turn
                    .pending
                    .iter()
                    .all(|tool| self.core.call_in_background(&tool.call_id))
        });
        if nothing_blocks {
            self.prompt.cleared_steer = steer;
        }
        if moved || self.prompt.cleared_steer == steer {
            EventOutcome::Noop
        } else {
            EventOutcome::InterruptWithQueued
        }
    }

    fn promote_next_queued_turn_to_request(&mut self) {
        if self.queue_mut().promote_turn_to_request() {
            schedule::steer(self);
        }
    }

    pub(super) fn interrupt_with_next_queued(&mut self) {
        if self.interrupt_has_to_wait() {
            let steer = self.queue().request_ids().next();
            self.prompt.interrupting_steer = steer;
            return;
        }
        if self.defer_queued_compaction_handoff() {
            return;
        }
        // The cancel ends every steer of the turn, which the next turns take up.
        let interrupted = self.queue_mut().take_for_interrupt();
        self.discard_turn(crate::app::TurnEnd::Cancelled);
        if self.queue_mut().restore_interrupted(interrupted) {
            self.conversation.runtime.turns.pause = None;
            self.start_next_queued_input();
        }
    }

    /// Whether interrupting now would lose a dequeued message, or the summary a
    /// native agent is writing.
    fn interrupt_has_to_wait(&self) -> bool {
        self.prepares_queued_turn() || self.native_agent_compacts()
    }

    /// Interrupts for the steer that waited to, unless the agent read it
    /// meanwhile. Returns whether it is still to be sent that way.
    pub(super) fn resume_interrupt(&mut self) -> bool {
        let steer = self.prompt.interrupting_steer.take();
        let due = steer.is_some() && self.queue().request_ids().next() == steer;
        if due {
            self.interrupt_with_next_queued();
        }
        due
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
                .handle_event(&mut pctx, ev, true, &mut self.core.clipboard, now)
        };
        self.dispatch_input_action(action)
    }

    fn prompt_escape_owned_by_vim(&self) -> bool {
        if !self.prompt.input.vim_enabled(self.prompt_win()) {
            return false;
        }
        match self.prompt_win().vim_mode() {
            crate::smelt_edit::VimMode::Insert
            | crate::smelt_edit::VimMode::Visual
            | crate::smelt_edit::VimMode::VisualLine => true,
            crate::smelt_edit::VimMode::Normal => self.prompt_vim_has_pending_input(),
        }
    }

    fn apply_prompt_escape_to_input(&mut self, ev: Event, now: std::time::Instant) {
        let mut pctx = crate::input::prompt_ctx_mut(&mut self.ui);
        self.prompt
            .handle_event(&mut pctx, ev, false, &mut self.core.clipboard, now);
    }

    pub(super) fn dispatch_input_action(&mut self, action: Action) -> EventOutcome {
        match action {
            Action::Submit {
                submission,
                cut,
                stage,
            } => EventOutcome::Submit {
                submission,
                cut,
                stage,
            },
            Action::SubmitEmpty => self.handle_empty_submit(),
            Action::ViewImage => {
                let opened = self.view_image();
                self.notice_unless_opened(opened);
                EventOutcome::Noop
            }
            Action::CenterScroll => {
                self.prompt_win_mut().pending_recenter = true;
                EventOutcome::Noop
            }
            Action::PanColumns(d) => {
                self.pan_prompt_columns(d);
                EventOutcome::Noop
            }
            Action::NotifyError(msg) => {
                self.notify_error(msg);
                EventOutcome::Noop
            }
            Action::Redraw | Action::Noop => EventOutcome::Noop,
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
    pub(super) fn open_at_cursor(&mut self, win: crate::smelt_edit::WinId) -> bool {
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
            let viewport_cols = win.viewport.map(|v| v.content_width).unwrap_or(0);
            win.pan_by_columns(delta, viewport_cols);
        }
    }

    pub(super) fn edit_in_editor(&mut self) {
        let text = self
            .prompt
            .input
            .labelled_text(crate::input::prompt_ctx_ref(&self.ui));
        let lua = self.lua.execution();
        if crate::lua::scope_app(self, || lua.call_editor("edit_prompt", text.as_str())) {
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
        smelt_view::display_layout::update_kitty_geometry();
        let width_changed = w != self.last_width;
        self.last_width = w;
        self.last_height = h;
        let _ = self
            .ui
            .dispatch_event(crate::smelt_edit::Event::Resize(w, h), &mut |_, _, _| {});
        self.refresh_main_layout();
        if width_changed {
            self.ui.cancel_pointer_interaction();
        }
    }

    // ── Input processing (commands, settings, rewind, shell) ─────────────

    pub(super) fn remember_prompt(&mut self, text: String) {
        if let Some(entry) = self.prompt.history.push(text) {
            self.conversation.open_mut().record_prompt(entry);
        }
    }

    pub(super) fn prompt_command<'a>(&self, input: &'a str) -> Option<&'a str> {
        let trimmed = smelt_buffer::text::trim_whitespace(input);
        let is_from_paste = self.prompt.input.skip_shell_escape();
        let is_command = match crate::commands::parse_command_line(trimmed) {
            crate::commands::ParsedCommand::Slash { name, .. } => self.has_command_name(name),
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
    pub(crate) fn close_overlay_leaf(&mut self, win_id: crate::smelt_edit::WinId) {
        self.prompt.placeholders.clear(win_id);
        self.scroll.cancel_window(win_id);
        let released = self.ui.win_close(win_id);
        self.release_lua_callbacks(released);
    }

    /// Close an overlay by id without assuming its first layout leaf is a window.
    pub(crate) fn close_overlay(&mut self, overlay_id: crate::smelt_edit::OverlayId) {
        self.release_approval(crate::smelt_edit::ModalOwner::Overlay(overlay_id));
        let released = self.ui.overlay_close_tree(overlay_id);
        self.release_lua_callbacks(released);
    }

    /// Close a window-owned decoration and clean up leaf Lua callbacks.
    pub(crate) fn close_decoration(&mut self, decoration_id: crate::smelt_edit::DecorationId) {
        let released = self.ui.decoration_close_tree(decoration_id);
        self.release_lua_callbacks(released);
    }

    /// Tell an overlay that the user dismissed it, once, through the first
    /// listener. A layout can put arbitrary decorations before the window that
    /// owns the overlay's lifecycle.
    pub(crate) fn dismiss_overlay(&mut self, overlay_id: crate::smelt_edit::OverlayId) {
        let Some(overlay) = self.ui.overlay(overlay_id) else {
            return;
        };
        let event = crate::smelt_edit::WinEvent::Dismiss;
        let Some(target) = overlay
            .layout
            .leaves_in_order()
            .into_iter()
            .map(|p| crate::smelt_edit::WinId(p.0))
            .find(|win| self.ui.has_win_event(*win, event))
        else {
            return;
        };
        self.ui.fire_win_event(
            target,
            event,
            crate::smelt_edit::Payload::None,
            &mut self.lua.ui_callback(),
        );
        self.flush_lua_callbacks();
    }

    /// True when the active modal blocks engine-event drain.
    pub(crate) fn modal_blocks_agent(&self) -> bool {
        self.ui.active_modal_blocks_agent()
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
    pub(crate) fn run_key_cascade(&mut self, k: KeyEvent) -> crate::smelt_edit::Status {
        use crate::smelt_edit::Status;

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
            handled |= self.invoke_lua_callback(handle, win, &crate::smelt_edit::Payload::None);
        }
        self.flush_lua_callbacks();
        if let (crate::smelt_edit::ModalOwner::Overlay(overlay), false) = (owner, handled) {
            self.close_overlay(overlay);
        }
        Status::Consumed
    }

    /// Run the focused leaf's keymap for `k`.
    fn dispatch_leaf_key(&mut self, k: KeyEvent) -> Option<EventOutcome> {
        matches!(
            self.ui
                .dispatch_key(k.code, k.modifiers, &mut self.lua.ui_callback()),
            crate::smelt_edit::Status::Consumed
        )
        .then_some(EventOutcome::Noop)
    }

    pub(crate) fn run_paste_fallback(&mut self, content: String) -> crate::smelt_edit::Status {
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
            crate::smelt_edit::VimMode::Visual | crate::smelt_edit::VimMode::VisualLine => true,
            crate::smelt_edit::VimMode::Normal if !win.vim_state().is_idle() => false,
            crate::smelt_edit::VimMode::Normal | crate::smelt_edit::VimMode::Insert => {
                return StatefulViewerKeyDispatch::NotApplicable;
            }
        };

        // Only global bindings beat Vim here; scoped keys sit below it.
        if visual && self.dispatch_lua_keymap(k, KeymapReach::Global).is_some() {
            return StatefulViewerKeyDispatch::Consumed;
        }
        if matches!(
            self.dispatch_viewer_vim_key(win_id, k),
            crate::smelt_edit::Status::Consumed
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
        let in_insert = vim_enabled && vim_mode == crate::smelt_edit::VimMode::Insert;
        let insert_escape =
            in_insert && k.code == KeyCode::Esc && k.modifiers == KeyModifiers::NONE;
        if in_insert && !insert_escape {
            return false;
        }
        if k.code == KeyCode::Esc
            && vim_enabled
            && vim_mode == crate::smelt_edit::VimMode::Normal
            && vim_idle
        {
            return false;
        }
        matches!(
            self.dispatch_viewer_vim_key(win, k),
            crate::smelt_edit::Status::Consumed
        )
    }

    fn viewer_key_context(
        &self,
        win_id: crate::smelt_edit::WinId,
    ) -> Option<(crate::smelt_edit::BufId, u16, bool)> {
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
        win_id: crate::smelt_edit::WinId,
    ) -> Option<(crate::smelt_edit::BufId, u16, bool)> {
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
        win_id: crate::smelt_edit::WinId,
        k: KeyEvent,
    ) -> crate::smelt_edit::Status {
        use crate::smelt_edit::Status;
        let Some((buf_id, viewport_rows, uses_vim)) = self.viewer_cursor_context(win_id) else {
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
            crate::smelt_edit::DocumentKeyResult::Command(command) => {
                self.execute_viewer_command(win_id, buf_id, command, viewport_rows)
            }
            crate::smelt_edit::DocumentKeyResult::Consumed => Status::Consumed,
            crate::smelt_edit::DocumentKeyResult::Passthrough => Status::Ignored,
        }
    }

    /// Walk the jump list of the viewer window `win_id` as `Ctrl-O`, `Ctrl-I`
    /// or `''` would. Returns whether the cursor moved.
    pub(crate) fn jump_viewer(
        &mut self,
        win_id: crate::smelt_edit::WinId,
        jump: crate::smelt_edit::JumpMove,
    ) -> bool {
        use crate::smelt_edit::DocumentCommand;

        let Some((buf_id, viewport_rows, _)) = self.viewer_cursor_context(win_id) else {
            return false;
        };
        let (win, buf) = self.ui.win_and_buf_mut(win_id, buf_id);
        let (Some(win), Some(buf)) = (win, buf) else {
            return false;
        };
        let Some(command) = win.resolve_viewer_jump(buf, DocumentCommand::Jump(jump)) else {
            return false;
        };
        self.execute_viewer_command(win_id, buf_id, command, viewport_rows);
        true
    }

    /// Leave the cursor of the viewer window `win_id` in its jump list, before
    /// a host-driven move such as a reveal.
    pub(crate) fn record_viewer_jump(&mut self, win_id: crate::smelt_edit::WinId) {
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
        motion: crate::smelt_edit::BlockMotion,
        count: usize,
    ) -> bool {
        use crate::smelt_edit::{DocumentCommand, Motion};

        let win_id = crate::app::TRANSCRIPT_WIN;
        if self.app_focus != crate::app::AppFocus::Content {
            return false;
        }
        let Some((buf_id, viewport_rows, _)) = self.viewer_cursor_context(win_id) else {
            return false;
        };
        self.execute_viewer_command(
            win_id,
            buf_id,
            DocumentCommand::Move {
                motion: Motion::Block(motion),
                count: Some(count),
            },
            viewport_rows,
        );
        true
    }

    fn execute_viewer_command(
        &mut self,
        win_id: crate::smelt_edit::WinId,
        buf_id: crate::smelt_edit::BufId,
        command: crate::smelt_edit::DocumentCommand,
        viewport_rows: u16,
    ) -> crate::smelt_edit::Status {
        use crate::smelt_edit::{DocumentCommand, Status};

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
            match win.resolve_viewer_jump(buf, command) {
                Some(command) => (command, register),
                None => return Status::Consumed,
            }
        };
        let now = self.core.clock.instant_now();
        let copied = if self.win_uses_document_view(win_id) {
            self.execute_document_view_command_for_win(win_id, command, viewport_rows, now)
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
        Status::Consumed
    }

    /// Put a viewer yank in the register `"` named: a named register keeps
    /// the system clipboard as it was, `"_` drops the text, and any other
    /// register goes to the clipboard.
    fn yank_to_register(&mut self, out: crate::smelt_edit::CopyOutput, register: Option<char>) {
        match register {
            Some('_') => {}
            Some(name) if name.is_ascii_alphabetic() => {
                let ring = &mut self.core.clipboard.kill_ring;
                ring.store(name, out.kill_ring, false);
                let (text, linewise) = ring
                    .register(name)
                    .map(|(text, linewise)| (text.clone(), linewise))
                    .unwrap_or_default();
                ring.set_with_linewise(text, linewise);
            }
            _ => {
                self.core
                    .clipboard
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
                let lua = self.lua.execution();
                if path.to_str().is_some_and(|p| {
                    crate::lua::scope_app(self, || lua.call_editor("open_link", (p, line, col)))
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

        let body = match self.core.clipboard.write(text) {
            Ok(()) => {
                self.core
                    .clipboard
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
        win_id: crate::smelt_edit::WinId,
        action: crate::keymap::TextAction,
    ) -> crate::smelt_edit::Status {
        use crate::keymap::TextAction;
        use crate::smelt_edit::text::{next_grapheme_boundary, prev_grapheme_boundary, CharClass};
        use crate::smelt_edit::{DocumentCommand, Motion, Status, WordTo};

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
            self.execute_viewer_command(
                win_id,
                buf_id,
                DocumentCommand::StartVisual,
                viewport_rows,
            );
        } else if !extending && !uses_vim && action != TextAction::CopySelection {
            self.execute_viewer_command(
                win_id,
                buf_id,
                DocumentCommand::ClearSelection,
                viewport_rows,
            );
        }
        if let Some(command) = command {
            return self.execute_viewer_command(win_id, buf_id, command, viewport_rows);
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
mod tests {
    use crate::app::test_harness::{Action, TestApp};
    use crate::app::working::TurnPhase;
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
    use protocol::AgentMode;
    use smelt_harness::session_host::schedule;
    use std::sync::{Mutex, MutexGuard, OnceLock};

    #[test]
    fn key_releases_are_ignored_without_disabling_key_repeat() {
        let mut app = TestApp::builder().build();
        for kind in [
            KeyEventKind::Press,
            KeyEventKind::Repeat,
            KeyEventKind::Release,
        ] {
            app.tui
                .dispatch_terminal_event(Event::Key(KeyEvent::new_with_kind(
                    KeyCode::Char('a'),
                    KeyModifiers::NONE,
                    kind,
                )));
        }

        assert_eq!(app.state().prompt_text, "aa");
    }

    #[test]
    fn running_esc_esc_cancels_but_single_esc_does_not() {
        let mut app = TestApp::builder().build();
        app.start_turn(1);

        app.press(KeyCode::Esc);
        assert!(
            app.agent_running(),
            "first Esc should only arm the Lua Esc Esc sequence"
        );

        app.press(KeyCode::Esc);
        assert!(
            !app.agent_running(),
            "second Esc should resolve the Lua cancel sequence"
        );
    }

    #[test]
    fn running_esc_esc_drains_queued_input_before_canceling() {
        let mut app = TestApp::builder().build();
        app.start_turn(1);
        app.push_queued_message("queued steer".to_string());

        app.press(KeyCode::Esc);
        app.press(KeyCode::Esc);

        let state = app.state();
        assert!(
            state.agent_running,
            "Esc Esc with queued input should preserve the active turn"
        );
        assert!(
            state.queued_inputs.is_empty(),
            "queued input should be drained instead of left pending"
        );
        assert_eq!(state.prompt_text, "queued steer");
    }

    fn queue_stages(app: &TestApp) -> Vec<String> {
        app.tui
            .queued_rows()
            .iter()
            .map(|row| row.stage.as_str().to_owned())
            .collect()
    }

    fn insert_prompt_image(app: &mut TestApp, label: &str) {
        let mut pctx = crate::input::prompt_ctx_mut(&mut app.tui.ui);
        app.tui.prompt.input.insert_image(
            &mut pctx,
            label.to_string(),
            format!("data:image/png;base64,{label}"),
        );
    }

    fn lua_command_queue_guard() -> MutexGuard<'static, ()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn ctrl_c_clear_is_undoable_and_redoable() {
        let mut app = TestApp::builder().build();
        app.type_text("hello");

        app.press_mod(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(app.state().prompt_text, "");

        app.press_mod(KeyCode::Char('_'), KeyModifiers::CONTROL);
        assert_eq!(app.state().prompt_text, "hello");

        app.press_mod(KeyCode::Char('_'), KeyModifiers::ALT);
        assert_eq!(app.state().prompt_text, "");
    }

    #[test]
    fn ctrl_c_right_after_a_clear_neither_quits_nor_cancels() {
        let ctrl_c = |app: &mut TestApp| app.press_mod(KeyCode::Char('c'), KeyModifiers::CONTROL);

        let mut app = TestApp::builder().build();
        app.type_text("draft");
        ctrl_c(&mut app);
        ctrl_c(&mut app);
        assert!(!app.quit_requested());
        app.clock
            .advance(crate::app::scope_actions::CTRL_C_REPEAT_GRACE);
        ctrl_c(&mut app);
        assert!(app.quit_requested());

        let mut app = TestApp::builder().build();
        app.start_turn(1);
        app.type_text("draft");
        ctrl_c(&mut app);
        ctrl_c(&mut app);
        assert!(app.agent_running());
        app.clock
            .advance(crate::app::scope_actions::CTRL_C_REPEAT_GRACE);
        ctrl_c(&mut app);
        assert!(!app.agent_running());
    }

    #[test]
    fn cmd_z_and_cmd_shift_z_undo_redo_prompt_edits() {
        let mut app = TestApp::builder().build();
        app.type_text("hello");
        app.press_mod(KeyCode::Char('c'), KeyModifiers::CONTROL);

        app.press_mod(KeyCode::Char('z'), KeyModifiers::SUPER);
        assert_eq!(app.state().prompt_text, "hello");

        app.press_mod(
            KeyCode::Char('z'),
            KeyModifiers::SUPER.union(KeyModifiers::SHIFT),
        );
        assert_eq!(app.state().prompt_text, "");
    }

    #[test]
    fn empty_enter_promotes_turn_queue_to_request_queue() {
        let mut app = TestApp::builder().build();
        app.start_turn(1);
        app.type_text("check this first");
        app.press(KeyCode::Enter);
        assert_eq!(
            app.state().queued_inputs,
            vec!["check this first".to_string()]
        );
        assert_eq!(queue_stages(&app), vec!["turn".to_string()]);

        app.clear_actions();
        app.press(KeyCode::Enter);

        assert!(app.agent_running());
        assert_eq!(
            app.state().queued_inputs,
            vec!["check this first".to_string()]
        );
        assert_eq!(queue_stages(&app), vec!["request".to_string()]);
        assert!(app.actions().iter().any(|action| matches!(
            action,
            Action::EngineSend(cmd) if matches!(cmd.as_ref(), protocol::UiCommand::Steer { input, .. }
                    if input.provider_content().text_content() == "check this first")
        )));
    }

    #[test]
    fn empty_enter_promotes_turn_queue_during_compacting() {
        let mut app = TestApp::builder().build();
        app.start_turn(1);
        let _dispatch = app
            .tui
            .conversation
            .begin_dispatch()
            .expect("test turn enters dispatch");
        app.tui.working.begin(TurnPhase::Compacting);

        app.type_text("check this first");
        app.press(KeyCode::Enter);
        assert_eq!(
            app.state().queued_inputs,
            vec!["check this first".to_string()]
        );
        assert_eq!(queue_stages(&app), vec!["turn".to_string()]);

        app.clear_actions();
        app.press(KeyCode::Enter);

        assert!(app.agent_running());
        assert_eq!(
            app.state().queued_inputs,
            vec!["check this first".to_string()]
        );
        assert_eq!(queue_stages(&app), vec!["request".to_string()]);
        assert!(app.actions().iter().any(|action| matches!(
            action,
            Action::EngineSend(cmd) if matches!(cmd.as_ref(), protocol::UiCommand::Steer { input, .. }
                    if input.provider_content().text_content() == "check this first")
        )));
        assert!(!app.actions().iter().any(|action| matches!(
            action,
            Action::EngineSend(cmd) if matches!(cmd.as_ref(), protocol::UiCommand::StartTurn(_))
        )));
    }

    #[test]
    fn enter_promotes_queued_image_prompt_to_current_request() {
        let mut app = TestApp::builder().build();
        app.start_turn(1);
        app.type_text("see ");
        insert_prompt_image(&mut app, "pic.png");

        app.press(KeyCode::Enter);

        assert_eq!(app.state().queued_inputs, vec!["see [pic.png]".to_string()]);
        assert_eq!(queue_stages(&app), vec!["turn".to_string()]);

        app.clear_actions();
        app.press(KeyCode::Enter);

        assert_eq!(queue_stages(&app), vec!["request".to_string()]);
        assert!(app.actions().iter().any(|action| matches!(
            action,
            Action::EngineSend(cmd) if matches!(cmd.as_ref(), protocol::UiCommand::Steer { input, .. }
                if input.provider_content().image_count() == 1)
        )));
    }

    #[test]
    fn queued_image_starts_next_turn_with_attachment() {
        let mut app = TestApp::builder().build();
        app.start_turn(1);
        app.type_text("inspect ");
        insert_prompt_image(&mut app, "pic.png");
        app.press(KeyCode::Enter);

        app.clear_actions();
        assert!(app.finish_turn());
        let _ = app.flush_persist();
        app.start_next_queued_input_if_idle();
        app.wait_for_turn_dispatch();
        app.feed_one(crate::app::test_harness::SourceEvent::Tick(0));

        assert!(app.actions().iter().any(|action| matches!(
            action,
            Action::EngineSend(cmd) if matches!(cmd.as_ref(), protocol::UiCommand::StartTurn(payload)
                if payload.input.provider_content().image_count() == 1)
        )));
    }

    #[test]
    fn request_queue_with_image_steers_and_unqueues_attachment() {
        let mut app = TestApp::builder().build();
        app.start_turn(1);
        app.type_text("see ");
        insert_prompt_image(&mut app, "pic.png");

        app.press_mod(KeyCode::Enter, KeyModifiers::CONTROL);

        assert_eq!(app.state().queued_inputs, vec!["see [pic.png]".to_string()]);
        assert_eq!(queue_stages(&app), vec!["request".to_string()]);
        assert_eq!(app.state().prompt_text, "");
        assert!(app.actions().iter().any(|action| matches!(
            action,
            Action::EngineSend(cmd) if matches!(cmd.as_ref(), protocol::UiCommand::Steer { input, .. }
                if matches!(input, protocol::StartTurnInput::User {
                    content,
                    display: Some(display),
                    image_placement: Some(placement),
                    command: false,
                    ..
                } if content.image_count() == 1
                    && display == "see [pic.png]"
                    && placement.source == format!("see {}", crate::input::ATTACHMENT_MARKER)
                    && placement.image_indices == [0]))
        )));

        app.clear_actions();
        app.press(KeyCode::Esc);
        app.press(KeyCode::Esc);

        assert!(app.actions().iter().any(|action| matches!(
            action,
            Action::EngineSend(cmd) if matches!(cmd.as_ref(), protocol::UiCommand::Withdraw { ids } if ids.len() == 1)
        )));
        assert_eq!(
            app.state().queued_inputs,
            vec!["see [pic.png]".to_string()],
            "the steer stays queued until the engine gives it back"
        );
        assert_eq!(app.state().prompt_text, "");

        app.answer_withdraw();

        assert!(app.agent_running());
        assert!(app.state().queued_inputs.is_empty());
        assert_eq!(
            app.state().prompt_text,
            format!("see {}", crate::input::ATTACHMENT_MARKER)
        );
        assert_eq!(
            app.tui
                .prompt
                .input
                .build_content(app.tui.prompt_buf())
                .image_count(),
            1
        );
    }

    #[test]
    fn unqueue_preserves_image_order_and_existing_prompt() {
        let mut app = TestApp::builder().build();
        app.start_turn(1);
        app.type_text("first ");
        insert_prompt_image(&mut app, "one.png");
        app.press(KeyCode::Enter);
        app.type_text("second ");
        insert_prompt_image(&mut app, "two.png");
        app.press(KeyCode::Enter);
        app.type_text("draft");
        insert_prompt_image(&mut app, "draft.png");

        app.press(KeyCode::Esc);
        app.press(KeyCode::Esc);

        let marker = crate::input::ATTACHMENT_MARKER;
        assert_eq!(
            app.state().prompt_text,
            format!("first {marker}\nsecond {marker}\ndraft{marker}")
        );
        let pctx = crate::input::prompt_ctx_ref(&app.tui.ui);
        let labels: Vec<_> = pctx
            .buf
            .attachments
            .iter()
            .map(|attachment| attachment.display_label())
            .collect();
        assert_eq!(labels, ["[one.png]", "[two.png]", "[draft.png]"]);
    }

    #[test]
    fn image_only_prompt_survives_queue_unqueue_and_requeue() {
        let mut app = TestApp::builder().build();
        app.start_turn(1);
        insert_prompt_image(&mut app, "pic.png");
        app.press(KeyCode::Enter);
        assert_eq!(queue_stages(&app), vec!["turn".to_string()]);

        app.press(KeyCode::Esc);
        app.press(KeyCode::Esc);
        assert_eq!(
            app.state().prompt_text,
            crate::input::ATTACHMENT_MARKER.to_string()
        );

        app.clear_actions();
        app.press_mod(KeyCode::Enter, KeyModifiers::CONTROL);
        assert_eq!(queue_stages(&app), vec!["request".to_string()]);
        assert!(app.actions().iter().any(|action| matches!(
            action,
            Action::EngineSend(cmd) if matches!(cmd.as_ref(), protocol::UiCommand::Steer { input, .. }
                if input.provider_content().image_count() == 1)
        )));
    }

    #[test]
    fn image_request_without_replay_is_rejected() {
        let image = protocol::Content::with_images(
            "see ".into(),
            vec![("pic.png".into(), "data:image/png;base64,pic".into())],
        );
        assert!(std::panic::catch_unwind(|| {
            crate::app::queue::QueuedInput::request("see [pic.png]", image, 0)
        })
        .is_err());
    }

    #[test]
    fn repeated_image_and_literal_label_rewind_to_exact_positions() {
        let mut app = TestApp::builder().build();
        app.type_text("original");
        app.press(KeyCode::Enter);
        let _ = app.flush_persist();
        app.type_text("literal [pic.png] before ");
        insert_prompt_image(&mut app, "pic.png");
        let id = app.tui.prompt_buf().attachments[0].clone();
        app.type_text(" between ");
        {
            let pctx = crate::input::prompt_ctx_mut(&mut app.tui.ui);
            let pos = pctx.buf.source().len();
            let copy = smelt_buffer::attachment::Attachment::image(
                "copy.png".into(),
                id.data_url().to_owned(),
            );
            pctx.buf.text_mut().insert_marker(pos, copy);
            pctx.buf.text_mut().insert_marker(pos, id);
            pctx.win.set_cpos(pctx.buf.source().len());
        }
        app.type_text(" after");
        let expected = app.state().prompt_text;
        app.press(KeyCode::Enter);
        app.press(KeyCode::Enter);
        app.press(KeyCode::Enter);
        app.press(KeyCode::Esc);
        app.press(KeyCode::Esc);

        assert_eq!(app.state().prompt_text, expected);
        let pctx = crate::input::prompt_ctx_ref(&app.tui.ui);
        let labels: Vec<_> = pctx.buf.attachments.iter().map(|a| a.label()).collect();
        assert_eq!(labels, ["pic.png", "pic.png", "copy.png"]);
        assert_eq!(pctx.buf.attachments[0], pctx.buf.attachments[1]);
        assert_eq!(
            app.tui.prompt.input.build_content(pctx.buf).image_count(),
            1
        );
    }

    #[test]
    fn promoted_image_interrupts_into_new_message_and_can_rewind() {
        let mut app = TestApp::builder().build();
        app.type_text("original");
        app.press(KeyCode::Enter);
        let _ = app.flush_persist();
        app.type_text("inspect ");
        insert_prompt_image(&mut app, "first.png");
        app.type_text(" then ");
        insert_prompt_image(&mut app, "second.png");
        app.press(KeyCode::Enter);
        app.press(KeyCode::Enter);
        assert_eq!(queue_stages(&app), vec!["request".to_string()]);

        app.clear_actions();
        app.press(KeyCode::Enter);
        app.wait_for_turn_dispatch();
        app.feed_one(crate::app::test_harness::SourceEvent::Tick(0));
        assert!(app.actions().iter().any(|action| matches!(
            action,
            Action::EngineSend(cmd) if matches!(cmd.as_ref(), protocol::UiCommand::StartTurn(payload)
                if payload.input.provider_content().image_count() == 2)
        )));
        assert!(app.state().queued_inputs.is_empty());
        app.press(KeyCode::Esc);
        app.press(KeyCode::Esc);
        app.wait_for_rewind();
        assert_eq!(
            app.state().prompt_text,
            format!("inspect {0} then {0}", crate::input::ATTACHMENT_MARKER)
        );
        let content = app.tui.prompt.input.build_content(app.tui.prompt_buf());
        assert_eq!(content.image_count(), 2);
        assert_eq!(content.image_labels(), vec!["[first.png]", "[second.png]"]);
    }

    #[test]
    fn paused_turn_resumes_then_sends_queued_image_and_rewinds_it() {
        let mut app = TestApp::builder().build();
        app.type_text("original");
        app.press(KeyCode::Enter);
        let _ = app.flush_persist();
        app.feed_one(crate::app::test_harness::SourceEvent::engine(
            protocol::EngineEvent::Turn(protocol::TurnEvent::TurnError {
                message: "quota exceeded".into(),
                kind: Some(protocol::ModelErrorKind::Quota),
                retry_at_ms: None,
            }),
        ));
        app.wait_for_turn_dispatch();
        assert_eq!(
            app.tui.prompt_work_state(),
            crate::app::PromptWorkState::Paused
        );
        app.type_text("retry with ");
        insert_prompt_image(&mut app, "pic.png");
        app.press(KeyCode::Enter);
        assert_eq!(queue_stages(&app), vec!["turn".to_string()]);

        app.clear_actions();
        app.press(KeyCode::Enter);
        assert!(app.agent_running() || app.tui.turn_submission_is_pending());
        assert_eq!(queue_stages(&app), vec!["turn".to_string()]);
        assert!(!app.actions().iter().any(|action| matches!(
            action,
            Action::EngineSend(cmd) if matches!(cmd.as_ref(), protocol::UiCommand::StartTurn(payload)
                if payload.input.provider_content().image_count() == 1)
        )));

        app.wait_for_turn_dispatch();
        assert!(app.finish_turn());
        app.wait_for_turn_dispatch();
        app.start_next_queued_input_if_idle();
        app.wait_for_turn_dispatch();
        app.feed_one(crate::app::test_harness::SourceEvent::Tick(0));
        assert!(app.actions().iter().any(|action| matches!(
            action,
            Action::EngineSend(cmd) if matches!(cmd.as_ref(), protocol::UiCommand::StartTurn(payload)
                if payload.input.provider_content().image_count() == 1)
        )));
        app.press(KeyCode::Esc);
        app.press(KeyCode::Esc);
        app.wait_for_rewind();
        assert_eq!(
            app.state().prompt_text,
            format!("retry with {}", crate::input::ATTACHMENT_MARKER)
        );
        assert_eq!(
            app.tui
                .prompt
                .input
                .build_content(app.tui.prompt_buf())
                .image_count(),
            1
        );
    }

    #[test]
    fn full_queue_keeps_image_in_prompt() {
        let mut app = TestApp::builder().build();
        app.start_turn(1);
        for _ in 0..crate::app::queue::MAX_QUEUED_MESSAGES {
            app.push_queued_message("waiting".to_string());
        }
        insert_prompt_image(&mut app, "pic.png");
        app.press_mod(KeyCode::Enter, KeyModifiers::CONTROL);

        assert_eq!(
            app.tui.queue().len(),
            crate::app::queue::MAX_QUEUED_MESSAGES
        );
        assert_eq!(
            app.state().prompt_text,
            crate::input::ATTACHMENT_MARKER.to_string()
        );
        assert_eq!(
            app.tui
                .prompt
                .input
                .build_content(app.tui.prompt_buf())
                .image_count(),
            1
        );
        assert!(!app.actions().iter().any(|action| matches!(
            action,
            Action::EngineSend(cmd) if matches!(cmd.as_ref(), protocol::UiCommand::Steer { .. })
        )));
    }

    #[test]
    fn ctrl_enter_queues_prompt_to_current_request() {
        let mut app = TestApp::builder().build();
        app.start_turn(1);
        app.push_queued_message("next turn".to_string());
        app.type_text("right now");

        app.clear_actions();
        app.press_mod(KeyCode::Enter, KeyModifiers::CONTROL);

        assert!(app.agent_running());
        assert_eq!(
            app.state().queued_inputs,
            vec!["right now".to_string(), "next turn".to_string()]
        );
        assert_eq!(
            queue_stages(&app),
            vec!["request".to_string(), "turn".to_string()]
        );
        assert!(app.actions().iter().any(|action| matches!(
            action,
            Action::EngineSend(cmd) if matches!(cmd.as_ref(), protocol::UiCommand::Steer { input, .. }
                    if input.provider_content().text_content() == "right now")
        )));
    }

    #[test]
    fn ctrl_enter_slash_command_queues_expansion_to_current_request() {
        let _guard = lua_command_queue_guard();
        let mut app = TestApp::builder().build();
        assert!(app.run_lua(
            r#"
                smelt.cmd.register("request-body", function(ctx)
                    local arg = ctx.args[1]
                    smelt.engine.submit_command({
                        name = "request-body",
                        body = "expanded " .. (arg or ""),
                        display = "request-body " .. (arg or ""),
                    })
                end, { busy = "queue_request" })
            "#
        ));
        app.start_turn(1);
        app.push_queued_message("next turn".to_string());
        app.type_text("/request-body now");

        app.clear_actions();
        app.press_mod(KeyCode::Enter, KeyModifiers::CONTROL);

        assert_eq!(
            app.state().queued_inputs,
            vec!["/request-body now".to_string(), "next turn".to_string()]
        );
        assert_eq!(
            queue_stages(&app),
            vec!["request".to_string(), "turn".to_string()]
        );
        assert!(app.actions().iter().any(|action| matches!(
            action,
            Action::EngineSend(cmd) if matches!(cmd.as_ref(), protocol::UiCommand::Steer { input, .. }
                    if input.provider_content().text_content() == "expanded now"
                        && matches!(input, protocol::StartTurnInput::User { command: true, .. }))
        )));
    }

    #[test]
    fn empty_enter_interrupts_promoted_request_queue() {
        let mut app = TestApp::builder().build();
        app.start_turn(1);
        app.type_text("run now");
        app.press(KeyCode::Enter);
        app.press(KeyCode::Enter);
        assert_eq!(queue_stages(&app), vec!["request".to_string()]);

        app.clear_actions();
        app.press(KeyCode::Enter);
        app.wait_for_turn_dispatch();
        app.feed_one(crate::app::test_harness::SourceEvent::Tick(0));

        assert!(app.agent_running());
        assert!(app.state().queued_inputs.is_empty());
        assert!(
            !app.actions().iter().any(|action| matches!(
                action,
                Action::EngineSend(cmd) if matches!(cmd.as_ref(), protocol::UiCommand::Withdraw { .. })
            )),
            "the cancel ends the turn's steers, so none is withdrawn"
        );
        assert!(app.actions().iter().any(|action| matches!(
            action,
            Action::EngineSend(cmd) if matches!(cmd.as_ref(), protocol::UiCommand::Cancel)
        )));
        assert!(app.actions().iter().any(|action| matches!(
            action,
            Action::EngineSend(cmd) if matches!(cmd.as_ref(), protocol::UiCommand::StartTurn(payload) if payload.input.provider_content().text_content() == "run now")
        )));
    }

    fn pending_queued_interrupt() -> (TestApp, std::sync::mpsc::Sender<()>) {
        let mut app = TestApp::builder().build();
        app.start_submitted_turn("initial");
        app.flush_persist();
        for message in ["first", "second"] {
            app.type_text(message);
            app.press(KeyCode::Enter);
        }
        let (started, release) = app.tui.conversation.submissions.pause_input();
        app.press(KeyCode::Enter);
        app.press(KeyCode::Enter);
        started
            .recv_timeout(smelt_test_support::wait::WATCHDOG)
            .unwrap();
        app.drain_engine_sends();
        for _ in 0..4 {
            app.press(KeyCode::Enter);
        }
        assert!(!app.drain_engine_sends().iter().any(|command| matches!(
            command,
            protocol::UiCommand::Steer { .. } | protocol::UiCommand::Cancel
        )));
        (app, release)
    }

    #[test]
    fn replacing_a_queued_request_during_preparation_steers_the_replacement() {
        let (mut app, release) = pending_queued_interrupt();
        assert!(app.tui.drain_queued_inputs_into_prompt());
        assert_eq!(app.state().prompt_text, "second");
        app.type_text(" edited");
        app.press(KeyCode::Enter);
        app.press(KeyCode::Enter);
        release.send(()).unwrap();
        app.wait_for_turn_dispatch();
        let sends = app.drain_engine_sends();
        assert!(!sends
            .iter()
            .any(|cmd| matches!(cmd, protocol::UiCommand::Cancel)));
        assert!(sends
            .iter()
            .any(|cmd| matches!(cmd, protocol::UiCommand::Steer { input, .. }
            if input.provider_content().text_content() == "second edited")));
    }

    #[test]
    fn rapid_queued_interrupts_keep_both_messages_in_model_context() {
        let (mut app, release) = pending_queued_interrupt();
        release.send(()).unwrap();
        app.wait_for_turn_dispatch();

        let sends = app.drain_engine_sends();
        assert!(!sends
            .iter()
            .any(|cmd| matches!(cmd, protocol::UiCommand::Steer { .. })));
        let last = sends
            .iter()
            .rev()
            .find_map(|command| match command {
                protocol::UiCommand::StartTurn(payload) => Some(payload),
                _ => None,
            })
            .unwrap();
        assert_eq!(last.input.provider_content().text_content(), "second");
        let history = &last.history.items().unwrap().items;
        let users: Vec<_> = history
            .iter()
            .filter_map(|item| match item {
                protocol::HistoryItem::User { content, .. } => Some(content.text_content()),
                _ => None,
            })
            .collect();
        assert_eq!(users, ["initial", "first"]);
        assert!(app.state().queued_inputs.is_empty());
    }

    #[test]
    fn turn_dispatches_while_the_session_writer_is_busy() {
        let mut app = TestApp::builder().build();
        app.type_text("baseline");
        app.press(KeyCode::Enter);
        app.wait_for_turn_dispatch();
        assert!(app.finish_turn());
        let _ = app.flush_persist();

        let release_persistence = app.pause_persistence();
        app.type_text("next request");
        app.press(KeyCode::Enter);
        app.wait_for_turn_dispatch();

        assert!(app.agent_running());
        assert!(!app.tui.turn_submission_is_pending());
        assert!(!app.session_is_read_only());
        assert_eq!(app.state().prompt_text, "");
        release_persistence
            .send(())
            .expect("release session writer");
        assert!(matches!(
            app.flush_persist(),
            smelt_session::writer::PersistenceFlushOutcome::Durable
        ));
        assert!(!app.session_is_read_only());
    }

    #[test]
    fn queued_process_status_dispatches_while_the_session_writer_is_busy() {
        let mut app = TestApp::builder().build();
        app.type_text("baseline");
        app.press(KeyCode::Enter);
        app.wait_for_turn_dispatch();
        assert!(app.finish_turn());
        let _ = app.flush_persist();

        let release_persistence = app.pause_persistence();
        let queued = crate::app::QueuedInput::Delivery(protocol::HistoryNote::notice(
            "background process finished",
        ));
        assert!(app.tui.start_queued_input(queued).is_ok());
        app.wait_for_turn_dispatch();
        assert!(app.agent_running());
        assert!(!app.tui.turn_submission_is_pending());
        release_persistence
            .send(())
            .expect("release session writer");
    }

    #[test]
    fn input_after_a_stopped_turn_starts_a_new_turn() {
        for cancelled in [false, true] {
            let mut app = TestApp::builder().build();
            app.start_submitted_turn("initial request");
            app.flush_persist();
            let release = app.pause_persistence();
            app.discard_turn(if cancelled {
                crate::app::TurnEnd::Cancelled
            } else {
                crate::app::TurnEnd::Complete
            });
            assert!(!app.agent_running());
            app.drain_engine_sends();
            app.type_text("follow-up");
            app.press(KeyCode::Enter);
            app.wait_for_turn_dispatch();
            assert!(queue_stages(&app).is_empty());
            assert!(app.agent_running());
            assert!(app.state().queued_inputs.is_empty());
            assert!(app.actions().iter().all(|action| !matches!(
                action,
                Action::EngineSend(command)
                    if matches!(command.as_ref(), protocol::UiCommand::Steer { .. } | protocol::UiCommand::Cancel)
            )));
            release.send(()).unwrap();
        }
    }

    #[test]
    fn ctrl_c_can_quit_while_a_stopped_turn_is_being_persisted() {
        for cancelled in [false, true] {
            let mut app = TestApp::builder().build();
            app.start_submitted_turn("initial request");
            app.flush_persist();
            let release = app.pause_persistence();
            app.discard_turn(if cancelled {
                crate::app::TurnEnd::Cancelled
            } else {
                crate::app::TurnEnd::Complete
            });
            assert!(app.tui.dispatch_terminal_event(Event::Key(KeyEvent::new(
                KeyCode::Char('c'),
                KeyModifiers::CONTROL,
            ))));
            release.send(()).unwrap();
            app.flush_persist();
        }
    }

    #[test]
    fn explicit_queue_acceptance_waits_only_for_provider_limits() {
        use crate::app::agent::TurnPause;
        use crate::app::{QueueStage, QueuedInput};
        use protocol::ModelErrorKind;

        for kind in [
            Some(ModelErrorKind::Cancelled),
            Some(ModelErrorKind::Quota),
            Some(ModelErrorKind::RateLimited),
            Some(ModelErrorKind::Network),
            None,
        ] {
            let waits = matches!(
                kind,
                Some(ModelErrorKind::Quota | ModelErrorKind::RateLimited)
            );
            for target in [QueueStage::Turn, QueueStage::Request] {
                for full in [false, true] {
                    let mut app = TestApp::builder().build();
                    let pause = TurnPause {
                        kind,
                        retry_at_ms: Some(123_000),
                    };
                    app.tui.conversation.runtime.turns.pause = Some(pause);
                    if full {
                        for _ in 0..crate::app::queue::MAX_QUEUED_MESSAGES {
                            assert!(app.tui.queue_mut().try_push(
                                crate::app::QueueStage::Turn,
                                QueuedInput::request(
                                    "queued",
                                    protocol::Content::text("queued"),
                                    0,
                                )
                            ));
                        }
                    }
                    assert_eq!(
                        schedule::enqueue(
                            &mut app.tui,
                            target,
                            QueuedInput::request(
                                "follow-up",
                                protocol::Content::text("follow-up"),
                                0,
                            ),
                        ),
                        !full,
                    );
                    assert_eq!(
                        app.tui.conversation.runtime.turns.pause,
                        if !full && !waits { None } else { Some(pause) },
                    );
                    if !full {
                        let expected = if waits { target } else { QueueStage::Turn };
                        assert_eq!(queue_stages(&app), vec![expected.as_str()]);
                    }
                }
            }
        }
    }

    #[test]
    fn command_after_cancellation_dispatches_without_an_extra_enter() {
        let _guard = lua_command_queue_guard();
        for (busy, modifiers) in [
            ("queue_command", KeyModifiers::NONE),
            ("queue_command", KeyModifiers::CONTROL),
            ("queue_request", KeyModifiers::NONE),
            ("queue_request", KeyModifiers::CONTROL),
        ] {
            let mut app = TestApp::builder().build();
            assert!(app.run_lua(&format!(
                r#"smelt.cmd.register("follow-up", function()
                    smelt.engine.submit_command({{ name = "follow-up", body = "next request", display = "follow-up" }})
                end, {{ busy = "{busy}" }})"#
            )));
            app.start_submitted_turn("initial request");
            app.flush_persist();
            let release = app.pause_persistence();
            app.discard_turn(crate::app::TurnEnd::Cancelled);
            app.type_text("/follow-up");
            app.press_mod(KeyCode::Enter, modifiers);
            app.wait_for_turn_dispatch();
            assert!(queue_stages(&app).is_empty());
            assert!(app.agent_running(), "command stayed paused: {busy}");
            assert!(app.state().queued_inputs.is_empty());
            release.send(()).unwrap();
        }
    }

    #[test]
    fn interrupt_starts_queued_request_while_the_writer_is_paused() {
        let mut app = TestApp::builder().build();
        app.type_text("first turn");
        app.press(KeyCode::Enter);
        app.wait_for_turn_dispatch();
        assert!(app.agent_running());
        let _ = app.flush_persist();
        app.feed_one(crate::app::test_harness::SourceEvent::engine(
            protocol::EngineEvent::Turn(protocol::TurnEvent::ToolStarted {
                invocation_id: protocol::InvocationId::new(1),
                call_id: "call-1".into(),
                tool_name: "read_file".into(),
                args: std::collections::HashMap::new(),
                called_at_ms: 1,
            }),
        ));

        app.type_text("run now");
        app.press(KeyCode::Enter);
        app.press(KeyCode::Enter);
        assert_eq!(queue_stages(&app), vec!["request".to_string()]);

        let release_persistence = app.pause_persistence();

        app.press(KeyCode::Enter);
        app.wait_for_turn_dispatch();
        assert!(app.agent_running(), "queued request did not start");
        assert!(app.state().queued_inputs.is_empty());

        release_persistence
            .send(())
            .expect("release terminal transition");
        let flush = app.flush_persist();
        assert!(
            matches!(
                flush,
                smelt_session::writer::PersistenceFlushOutcome::Durable
            ),
            "terminal transition did not become durable: {flush:?}"
        );

        assert!(
            !app.session_is_read_only(),
            "queued request made the session read-only: {}",
            app.tui.conversation.open().read_only_reason()
        );
        assert!(app.session_snapshot().history.iter().any(|item| {
            matches!(item, protocol::HistoryItem::User { content, .. }
                if content.text_content() == "run now")
        }));

        app.set_session_title(
            "Writable after interrupt".into(),
            "writable-after-interrupt".into(),
            None,
        );
        let _ = app.flush_persist();
        assert_eq!(
            app.session_snapshot().title.as_deref(),
            Some("Writable after interrupt")
        );
    }

    #[test]
    fn empty_enter_promotes_queued_custom_command_expansion() {
        let mut app = TestApp::builder().build();
        app.start_turn(1);
        assert!(app.run_lua(
            r#"smelt.engine.submit_command({ name = "queued-custom", body = "custom body", display = "queued-custom" })"#
        ));
        assert_eq!(
            app.state().queued_inputs,
            vec!["/queued-custom".to_string()]
        );
        assert_eq!(queue_stages(&app), vec!["turn".to_string()]);

        app.clear_actions();
        app.press(KeyCode::Enter);

        assert!(app.agent_running());
        assert_eq!(
            app.state().queued_inputs,
            vec!["/queued-custom".to_string()]
        );
        assert_eq!(queue_stages(&app), vec!["request".to_string()]);
        assert!(app.actions().iter().any(|action| matches!(
            action,
            Action::EngineSend(cmd) if matches!(cmd.as_ref(), protocol::UiCommand::Steer { input, .. }
                    if input.provider_content().text_content() == "custom body"
                        && matches!(input, protocol::StartTurnInput::User { command: true, .. }))
        )));
    }

    #[test]
    fn queue_request_busy_command_enqueues_expanded_request() {
        let _guard = lua_command_queue_guard();
        let mut app = TestApp::builder().build();
        assert!(app.run_lua(
            r#"
                smelt.cmd.register("qbody", function(ctx)
                    local arg = ctx.args[1]
                    smelt.engine.submit_command({
                        name = "qbody",
                        body = "expanded " .. (arg or ""),
                        display = "qbody " .. (arg or ""),
                    })
                end, { busy = "queue_request" })
            "#
        ));
        app.start_turn(1);
        app.type_text("/qbody arg");
        app.press(KeyCode::Enter);

        assert_eq!(app.state().queued_inputs, vec!["/qbody arg".to_string()]);
        assert_eq!(queue_stages(&app), vec!["turn".to_string()]);

        app.clear_actions();
        app.press(KeyCode::Enter);

        assert_eq!(queue_stages(&app), vec!["request".to_string()]);
        assert!(app.actions().iter().any(|action| matches!(
            action,
            Action::EngineSend(cmd) if matches!(cmd.as_ref(), protocol::UiCommand::Steer { input, .. }
                    if input.provider_content().text_content() == "expanded arg"
                        && matches!(input, protocol::StartTurnInput::User { command: true, .. }))
        )));
    }

    #[test]
    fn queue_request_busy_command_overrides_survive_interrupt_start() {
        let _guard = lua_command_queue_guard();
        let mut app = TestApp::builder().build();
        assert!(app.run_lua(
            r#"
                smelt.cmd.register("qoverride", function(_)
                    smelt.engine.submit_command({
                        name = "qoverride",
                        body = "override body",
                        overrides = { reasoning_effort = "high" },
                        display = "qoverride",
                    })
                end, { busy = "queue_request" })
            "#
        ));
        app.start_turn(1);
        app.type_text("/qoverride");
        app.press(KeyCode::Enter);
        app.press(KeyCode::Enter);
        assert_eq!(queue_stages(&app), vec!["request".to_string()]);

        app.clear_actions();
        app.press(KeyCode::Enter);
        app.wait_for_turn_dispatch();
        app.feed_one(crate::app::test_harness::SourceEvent::Tick(0));

        assert!(app.actions().iter().any(|action| matches!(
            action,
            Action::EngineSend(cmd) if matches!(cmd.as_ref(), protocol::UiCommand::StartTurn(payload)
                if payload.input.provider_content().text_content() == "override body"
                    && payload.reasoning_effort == protocol::ReasoningEffort::High)
        )));
    }

    #[test]
    fn invalid_busy_callback_rejects_prompt_submission_without_running_or_queueing() {
        for body in ["error('policy failed')", "return 'invalid'", "return {}"] {
            for modifiers in [KeyModifiers::NONE, KeyModifiers::CONTROL] {
                let mut app = TestApp::builder().build();
                assert!(app.run_lua(&format!(
                    r#"
                    smelt.cmd.register("probe", function() _G.probe_ran = 1 end, {{
                        busy = "run",
                        busy_fn = function(arg)
                            assert(smelt.engine.state().turn_active)
                            assert(arg == "some arguments")
                            {body}
                        end,
                    }})
                "#
                )));
                app.start_turn(1);
                app.type_text("/probe some arguments");
                app.press_mod(KeyCode::Enter, modifiers);
                assert!(app.state().queued_inputs.is_empty());
                assert_eq!(app.lua_int_global("probe_ran"), None);
                assert!(app.lua_messages_contain("cannot resolve /probe busy behavior"));
                assert_eq!(app.current_turn_id(), Some(1));
                assert!(app.agent_running());
            }
        }
    }

    #[test]
    fn blocked_slash_command_does_not_enqueue_while_running() {
        let mut app = TestApp::builder().build();
        assert!(app.run_lua(
            r#"
                smelt.cmd.register("blocked", function(_)
                    _G.blocked_ran = 1
                    smelt.engine.submit_command({ name = "blocked", body = "should not run", display = "blocked" })
                end, { busy = "reject" })
            "#
        ));
        app.start_turn(1);
        app.type_text("/blocked arg");
        app.press(KeyCode::Enter);

        assert!(app.state().queued_inputs.is_empty());
        assert_eq!(app.lua_int_global("blocked_ran"), None);
    }

    #[test]
    fn empty_enter_does_not_interrupt_for_turn_only_status_item() {
        let mut app = TestApp::builder().build();
        app.start_turn(1);
        let note = protocol::HistoryNote::notice("Background process 42 exited.");
        app.tui.queue_mut().try_push(
            crate::app::QueueStage::Turn,
            crate::app::QueuedInput::Delivery(note),
        );

        app.clear_actions();
        app.press(KeyCode::Enter);

        assert!(app.agent_running());
        assert_eq!(
            app.state().queued_inputs,
            vec!["Background process 42 exited.".to_string()]
        );
        assert_eq!(queue_stages(&app), vec!["turn".to_string()]);
        assert!(!app.actions().iter().any(|action| matches!(
            action,
            Action::EngineSend(cmd) if matches!(cmd.as_ref(), protocol::UiCommand::Cancel | protocol::UiCommand::Steer { .. } | protocol::UiCommand::StartTurn(_))
        )));
    }

    #[test]
    fn empty_enter_busy_without_agent_does_not_promote_to_request() {
        let mut app = TestApp::builder().build();
        assert!(app.run_lua("_G._busy_handle = smelt.work.busy('busy')"));
        app.type_text("wait for busy");
        app.press(KeyCode::Enter);
        assert_eq!(queue_stages(&app), vec!["turn".to_string()]);

        app.clear_actions();
        app.press(KeyCode::Enter);

        assert!(!app.agent_running());
        assert_eq!(app.state().queued_inputs, vec!["wait for busy".to_string()]);
        assert_eq!(queue_stages(&app), vec!["turn".to_string()]);
        assert!(!app.actions().iter().any(|action| matches!(
            action,
            Action::EngineSend(cmd) if matches!(cmd.as_ref(), protocol::UiCommand::Steer { .. })
        )));
    }

    #[test]
    fn steered_ack_drains_only_request_queue() {
        let mut app = TestApp::builder().build();
        app.start_turn(1);
        app.push_queued_message("request now".to_string());
        app.push_queued_message("next turn".to_string());
        app.press(KeyCode::Enter);
        assert_eq!(
            queue_stages(&app),
            vec!["request".to_string(), "turn".to_string()]
        );

        app.feed_one(crate::app::test_harness::SourceEvent::engine(
            protocol::EngineEvent::Turn(protocol::TurnEvent::Steered {
                turn_id: 1,
                ids: vec![app.sent_steer_id("request now")],
                delta: protocol::HistoryDelta::new(
                    app.session_message_count(),
                    vec![
                        protocol::HistoryItem::user(protocol::Content::text("request now"))
                            .with_sent_at_ms(1_742_567_823_000),
                    ],
                ),
            }),
        ));

        assert_eq!(app.state().queued_inputs, vec!["next turn".to_string()]);
        assert_eq!(queue_stages(&app), vec!["turn".to_string()]);

        app.clear_actions();
        app.press(KeyCode::Enter);

        assert_eq!(app.state().queued_inputs, vec!["next turn".to_string()]);
        assert_eq!(queue_stages(&app), vec!["request".to_string()]);
        assert!(app.actions().iter().any(|action| matches!(
            action,
            Action::EngineSend(cmd) if matches!(cmd.as_ref(), protocol::UiCommand::Steer { input, .. }
                    if input.provider_content().text_content() == "next turn")
        )));
    }

    #[test]
    fn interrupt_keeps_pending_delivery_before_queued_message() {
        let mut app = TestApp::builder().build();
        app.start_turn(1);
        app.tui
            .handle_job_completed(smelt_tools::process::JobCompletion {
                id: "4242".into(),
                name: None,
                exit_code: Some(0),
                termination: protocol::JobTermination::Exited,
                output: String::new(),
            });
        app.push_queued_message("interrupt now".to_string());
        app.press(KeyCode::Enter);
        app.press(KeyCode::Enter);
        app.wait_for_turn_dispatch();

        let history = app.session_history();
        let delivery = history
            .iter()
            .position(|item| {
                item.as_note()
                    .is_some_and(|note| note.delivery_event().is_some())
            })
            .expect("the delivery joins the history");
        let message = history
            .iter()
            .position(|item| {
                matches!(item, protocol::HistoryItem::User { content, .. }
                    if content.text_content() == "interrupt now")
            })
            .expect("the queued message starts the next turn");
        assert!(delivery < message);
        assert!(app.tui.conversation.runtime.pending.appends().is_empty());
    }

    #[test]
    fn interrupt_starts_request_queue_before_turn_queue() {
        let mut app = TestApp::builder().build();
        app.start_turn(1);
        app.push_queued_message("run first".to_string());
        app.push_queued_message("run second".to_string());
        app.press(KeyCode::Enter);
        assert_eq!(
            queue_stages(&app),
            vec!["request".to_string(), "turn".to_string()]
        );

        app.clear_actions();
        app.press(KeyCode::Enter);
        app.wait_for_turn_dispatch();
        app.feed_one(crate::app::test_harness::SourceEvent::Tick(0));

        assert!(app.agent_running());
        assert_eq!(app.state().queued_inputs, vec!["run second".to_string()]);
        assert_eq!(queue_stages(&app), vec!["turn".to_string()]);
        assert!(app.actions().iter().any(|action| matches!(
            action,
            Action::EngineSend(cmd) if matches!(cmd.as_ref(), protocol::UiCommand::StartTurn(payload) if payload.input.provider_content().text_content() == "run first")
        )));
    }

    #[test]
    fn empty_enter_continue_does_not_add_user_block() {
        let mut app = TestApp::builder().build();
        app.type_text("before");
        app.press(KeyCode::Enter);
        app.wait_for_turn_dispatch();
        let first_turn_id = app.current_turn_id().expect("first turn starts");
        app.push_assistant_text("done");
        app.feed_one(crate::app::test_harness::SourceEvent::engine(
            protocol::EngineEvent::Turn(protocol::TurnEvent::TurnComplete {
                turn_id: first_turn_id,
                history: None,
                meta: None,
            }),
        ));
        let user_blocks_before = app
            .tui
            .conversation
            .transcript()
            .history()
            .window()
            .iter()
            .filter_map(|id| app.tui.conversation.transcript().history().block(*id))
            .filter(|block| matches!(block, smelt_core::Block::User { .. }))
            .count();
        app.clear_actions();

        app.wait_for_turn_dispatch();
        app.press(KeyCode::Enter);
        app.wait_for_turn_dispatch();
        app.feed_one(crate::app::test_harness::SourceEvent::Tick(0));

        assert!(app.agent_running());
        let history = app.tui.conversation.transcript().history();
        let user_blocks_after = history
            .window()
            .iter()
            .filter_map(|id| history.block(*id))
            .filter(|block| matches!(block, smelt_core::Block::User { .. }))
            .count();
        assert_eq!(user_blocks_after, user_blocks_before);
        assert!(app.actions().iter().any(|action| matches!(
            action,
            Action::EngineSend(cmd) if matches!(cmd.as_ref(), protocol::UiCommand::StartTurn(payload) if payload.input.provider_content().is_empty())
        )));
    }

    #[test]
    fn vim_insert_esc_bypasses_global_esc_prefix_on_focused_surface() {
        let mut app = TestApp::builder().with_vim(true).build();
        assert!(app.run_lua(
            r#"
                smelt.keymap.set("", "<Esc><Esc>", function()
                    _G.esc_esc_hit = (_G.esc_esc_hit or 0) + 1
                end)
            "#
        ));
        app.tui.handle_resize(80, 16);
        app.tui
            .push_block(smelt_transcript::transcript_model::Block::Text {
                content: "transcript row".to_string().into(),
            });
        app.render_silent();
        app.tui.app_focus = crate::app::AppFocus::Content;
        app.tui.ui.set_focus(crate::app::TRANSCRIPT_WIN);
        app.tui
            .transcript_win_mut()
            .configure(|c| c.vim_enabled = true);
        app.tui
            .transcript_win_mut()
            .set_vim_mode(crate::smelt_edit::VimMode::Insert);

        app.press(KeyCode::Esc);

        assert_eq!(
            app.tui.transcript_win().vim_mode(),
            crate::smelt_edit::VimMode::Normal
        );
        assert!(app.tui.timers.pending_chord.is_none());
        assert_eq!(app.lua_int_global("esc_esc_hit"), None);
    }

    #[test]
    fn lua_keymap_prefix_enters_pending_state_until_match() {
        let mut app = TestApp::builder().with_vim(true).build();
        assert!(app.run_lua(
            r#"
                smelt.keymap.set_leader("<space>")
                smelt.keymap.set("n", "<leader>r", function()
                    _G.leader_hit = (_G.leader_hit or 0) + 1
                end)
            "#
        ));
        app.tui
            .prompt_win_mut()
            .set_vim_mode(crate::smelt_edit::VimMode::Normal);

        app.press(KeyCode::Char(' '));

        assert_eq!(app.state().prompt_text, "");
        assert!(app.tui.timers.pending_chord.is_some());
        app.tui.publish_diff_signals();
        assert_eq!(
            app.tui
                .core
                .signals
                .get::<String>("keymap_pending")
                .as_deref(),
            Some("<space>")
        );

        app.press(KeyCode::Char('r'));

        assert_eq!(app.lua_int_global("leader_hit"), Some(1));
        assert!(app.tui.timers.pending_chord.is_none());
    }

    #[test]
    fn lua_keymap_prefix_clears_on_escape_cancel() {
        let mut app = TestApp::builder().with_vim(true).build();
        assert!(app.run_lua(
            r#"
                smelt.keymap.set_leader("<space>")
                smelt.keymap.set("n", "<leader>r", function()
                    _G.leader_hit = (_G.leader_hit or 0) + 1
                end)
            "#
        ));
        app.tui
            .prompt_win_mut()
            .set_vim_mode(crate::smelt_edit::VimMode::Normal);

        app.press(KeyCode::Char(' '));
        app.press(KeyCode::Esc);
        app.tui.publish_diff_signals();

        assert!(app.tui.timers.pending_chord.is_none());
        assert_eq!(
            app.tui
                .core
                .signals
                .get::<String>("keymap_pending")
                .as_deref(),
            Some("")
        );

        app.press(KeyCode::Char('r'));

        assert_eq!(app.lua_int_global("leader_hit"), None);
    }

    #[test]
    fn lua_keymap_prefix_mismatch_passes_current_prompt_key() {
        let mut app = TestApp::builder().build();

        app.press(KeyCode::Esc);

        assert!(app.tui.timers.pending_chord.is_some());

        app.press(KeyCode::Char('a'));

        assert!(app.tui.timers.pending_chord.is_none());
        assert_eq!(app.state().prompt_text, "a");
        assert_eq!(app.prompt_cpos(), 1);
    }

    #[test]
    fn vim_insert_plain_less_than_inserts_despite_named_key_prefixes() {
        let mut app = TestApp::builder()
            .with_vim(true)
            .with_mode(AgentMode::parse("write").unwrap())
            .build();

        app.press(KeyCode::Char('<'));

        assert!(app.tui.timers.pending_chord.is_none());
        assert_eq!(app.state().prompt_text, "<");
        assert_eq!(app.prompt_cpos(), 1);
    }

    #[test]
    fn transient_escape_prefix_expires() {
        let mut app = TestApp::builder().build();
        assert!(app.run_lua(
            r#"
                smelt.keymap.set("", "<Esc><Esc>", function()
                    _G.esc_esc_hit = (_G.esc_esc_hit or 0) + 1
                end)
            "#
        ));

        app.press(KeyCode::Esc);
        assert!(app.tui.timers.pending_chord.is_some());

        app.feed_one(crate::app::test_harness::SourceEvent::Tick(501));
        app.tui.publish_diff_signals();

        assert!(app.tui.timers.pending_chord.is_none());
        assert_eq!(
            app.tui
                .core
                .signals
                .get::<String>("keymap_pending")
                .as_deref(),
            Some("")
        );

        app.press(KeyCode::Esc);

        assert_eq!(app.lua_int_global("esc_esc_hit"), None);
        assert!(app.tui.timers.pending_chord.is_some());
    }

    #[test]
    fn modal_overlay_swallows_cmdline_open_key() {
        let mut app = TestApp::builder().build();
        let buf = app
            .tui
            .ui
            .buf_create(crate::smelt_edit::BufCreateOpts::default());
        let win = app
            .tui
            .ui
            .win_open_split(buf, crate::smelt_edit::WindowConfig::default())
            .expect("overlay test window opens");
        app.tui.ui.overlay_open(
            crate::smelt_edit::Overlay::new(
                crate::smelt_edit::LayoutTree::leaf(win),
                crate::smelt_edit::Anchor::ScreenCenter,
            )
            .modal(true),
        );
        assert!(app.state().active_modal.is_some());

        app.press(KeyCode::Char(':'));

        let state = app.state();
        assert!(state.active_modal.is_some());
        assert!(
            !state.cmdline_open,
            "':' must stay inside overlay routing while a modal overlay is active"
        );
        assert_eq!(state.prompt_text, "");
    }

    #[test]
    fn busy_submit_queues_without_starting_agent_turn() {
        let mut app = TestApp::builder().build();
        app.tui.busy_stack.push("background".to_string());
        app.type_text("run later");

        app.press(KeyCode::Enter);

        let state = app.state();
        assert!(
            !state.agent_running,
            "busy-only submit should not start an agent turn immediately"
        );
        assert_eq!(state.queued_inputs, vec!["run later".to_string()]);
        assert_eq!(state.prompt_text, "");
    }
}
