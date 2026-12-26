use super::*;
use smelt_core::signals::NotificationScope;

#[derive(Debug)]
pub(crate) struct Toast {
    pub summary: String,
    pub kind: smelt_core::messages::MessageKind,
    pub sticky: bool,
    pub scope: String,
    pub operation: Option<String>,
    pub session_id: Option<String>,
}

fn set_settings(part: &mut impl Configured, settings: smelt_core::config::ResolvedSettings) {
    let core = part.parts_mut().0;
    let old = std::mem::replace(&mut core.config.settings, settings);
    core.config.revision = core.config.revision.wrapping_add(1);
    if core.startup_overrides.request_audit_env.is_none() {
        core.config.request_audit =
            protocol::RequestAuditMode::parse(&core.config.settings.request_audit)
                .unwrap_or_default();
    }
    smelt_harness::lifecycle::apply_settings(part, &old);
}

impl TestApp {
    fn picker_overlays(&self) -> std::collections::HashSet<smelt_edit::OverlayId> {
        use smelt_edit::ScopeOwner;
        let ui = &self.tui.ui;
        ui.iter_wins()
            .filter_map(|(id, _)| ui.overlay_for_leaf(id))
            .filter(|id| {
                matches!(
                    ui.scope_name(ScopeOwner::Overlay(*id)),
                    Some("picker" | "picker.prompt")
                )
            })
            .collect()
    }

    pub(super) fn picker_count(&self) -> usize {
        self.picker_overlays().len()
            + usize::from(self.tui.ui.named_overlay("smelt.command_matches").is_some())
    }

    #[cfg(test)]
    pub(crate) fn has_picker(&self, win: WinId) -> bool {
        self.tui
            .ui
            .overlay_for_leaf(win)
            .is_some_and(|id| self.picker_overlays().contains(&id))
    }

    pub(crate) fn has_pickers(&self) -> bool {
        self.picker_count() > 0
    }

    pub fn builder() -> TestAppBuilder {
        TestAppBuilder::default()
    }

    /// Force the app into "agent turn active" state with the given
    /// `turn_id`. Subsequent engine source events flow through
    /// the active-turn dispatch path (`handle_engine_event` and
    /// `dispatch_control` with tool tracking) instead of the idle
    /// handler. No-op if a turn is already running.
    ///
    /// Used by the fuzz target to reach engine code paths a user would
    /// reach by submitting a prompt, without going through the full
    /// HTTP/auth-bearing `begin_agent_turn` flow.
    pub fn start_turn(&mut self, turn_id: u64) {
        let session = &mut self.session;
        if session.agent_is_running() {
            return;
        }
        session.conversation.begin_turn();
        // Like `turn::start`, so an earlier cancel does not end this turn.
        session.conversation.turns.begin(turn_id);
        session.turn_accepted(turn_id, None);
        session
            .core
            .session_control
            .begin_turn(session.conversation.id(), turn_id);
        session
            .conversation
            .set_active(Some(smelt_harness::session::agent::TurnState {
                turn_id,
                submitted_history_idx: session.session_history_len().saturating_sub(1),
                rewind_history_idx: None,
                assistant_output_started: false,
                _perf: smelt_perf::perf::begin("test_harness:turn"),
            }));
        // Production `dispatch_prepared_turn` flips `working` into `Working`
        // and publishes `turn_start` before yielding an active turn. The
        // harness short-circuits the HTTP-bearing dispatch path; mirror those
        // side effects so plugins and invariants see the same lifecycle.
        session
            .working
            .begin(smelt_harness::session::working::TurnPhase::Working);
        session.core.signals.emit_dyn(
            "turn_start",
            std::rc::Rc::new(smelt_core::signals::EventStub),
        );
        session.pump_lua();
        self.sync();
    }

    pub fn start_submitted_turn(&mut self, text: &str) {
        self.ensure_writer_ready();
        self.session.begin_agent_turn(text);
        self.wait_for_turn_dispatch();
        assert!(self.agent_running(), "test app has a usable model");
        self.sync();
    }

    /// Wait until a submitted turn finished preparing its input and context and
    /// was dispatched, without advancing the virtual clock. Key dispatch and
    /// rendering never call this wait implicitly.
    pub fn wait_for_turn_dispatch(&mut self) {
        self.wait_for_turn_dispatch_until(super::wait_deadline());
    }

    /// Wait explicitly for a dialog whose contents are loaded by a Lua worker.
    pub(crate) fn wait_for_lua_dialog(&mut self) {
        let deadline = super::wait_deadline();
        while self.state().active_modal.is_none() {
            self.advance_lua(deadline, "Lua dialog");
        }
    }

    /// Settle a selected stored rewind without making key dispatch wait for it.
    pub(crate) fn wait_for_rewind(&mut self) {
        let deadline = super::wait_deadline();
        while self.session.rewind_is_pending() {
            self.session.drain_persist_reports();
            if let Some(event) = self.session.take_event() {
                self.session.handle_event(event);
                self.session.pump_lua();
            }
            super::assert_before(deadline, "rewind");
            std::thread::sleep(super::POLL_INTERVAL);
        }
        self.sync();
    }

    pub(crate) fn wait_for_turn_dispatch_until(&mut self, deadline: std::time::Instant) {
        loop {
            self.session.drain_persist_reports();
            if let Some(event) = self.session.take_event() {
                self.session.handle_event(event);
            }
            self.session.pump_lua();
            if !self.session.turn_submission_is_pending() {
                break;
            }
            super::assert_before(deadline, "turn dispatch");
            std::thread::sleep(super::POLL_INTERVAL);
        }
        self.sync();
    }

    /// Complete the active synthetic turn through the normal engine-event path.
    pub fn finish_turn(&mut self) -> bool {
        let Some(turn_id) = self.current_turn_id() else {
            return false;
        };
        self.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
            protocol::TurnEvent::TurnComplete {
                turn_id,
                history: None,
                meta: None,
            },
        )));
        true
    }

    /// Whether an agent turn is currently active.
    pub fn agent_running(&self) -> bool {
        self.session.agent_is_running()
    }

    /// The turn that is running, which a queued one can follow at once.
    pub fn active_turn(&self) -> Option<u64> {
        self.session.conversation.turns.active_id()
    }

    pub(crate) fn pending_turn_tools(
        &self,
    ) -> impl Iterator<Item = &smelt_harness::session::agent::PendingTool> {
        let tools = self.session.conversation.pending_tools().iter();
        tools.filter(|tool| tool.origin == smelt_core::confirms::Origin::Turn)
    }

    /// Snapshot the pending invocation identities on the active turn. Returns
    /// an empty vector when no turn is active.
    pub fn pending_tool_invocation_ids(&self) -> Vec<protocol::InvocationId> {
        self.pending_turn_tools()
            .map(|tool| tool.invocation_id)
            .collect()
    }

    /// Whether streaming `text` / `thinking` / exec buffers currently hold
    /// uncommitted content. Used by post-event invariants that assert a
    /// specific event flushed the relevant buffer.
    pub fn streaming_state(&self) -> StreamingState {
        let (text, thinking, exec) = self.session.conversation.streaming_state();
        StreamingState {
            text,
            thinking,
            exec,
        }
    }

    /// User-facing session history length. Used by post-event invariants that
    /// assert compaction or `set_history` replaced the conversation.
    pub fn session_message_count(&self) -> usize {
        self.session.session_history_len()
    }

    /// Canonical session history as seen by the TUI. Focused engine-event and
    /// persistence state machines compare this against independent suffix and
    /// append models after every transition.
    pub fn session_history(&self) -> Vec<protocol::HistoryItem> {
        let conversation = &self.session.conversation;
        conversation
            .document()
            .history_range(0..conversation.history_len())
            .expect("read session history")
    }

    /// Id of the live session.
    pub fn session_id(&self) -> String {
        self.session.conversation.id().to_owned()
    }

    /// Fresh, unsaved session bound to this app's process id and working
    /// directory.
    pub fn new_session(&self) -> smelt_session::Session {
        smelt_session::Session::new(self.session.core.env.pid(), self.session.core.env.cwd())
    }

    /// Read-only copy of current session state, with its whole history, for
    /// integration assertions.
    pub(crate) fn session_snapshot(&self) -> smelt_session::Session {
        let mut session = self.session.conversation.session().clone();
        session.history = self.session_history();
        session
    }

    /// `turn_id` of the active agent turn, if any. Used by fuzz ops that
    /// synthesize engine events whose dispatch is gated on a matching id
    /// (e.g. `TurnComplete`, `Messages`).
    pub fn current_turn_id(&self) -> Option<u64> {
        self.session.active_agent_turn_id()
    }

    /// Number of messages already promoted into the active turn's request
    /// queue. Used by `Steered` invariants that assert ack drain semantics.
    pub fn queued_request_count(&self) -> usize {
        self.session.queue().request_ids().len()
    }

    /// The steer ids of the request queue, oldest first.
    pub fn queued_steer_ids(&self) -> Vec<protocol::SteerId> {
        self.session.queue().request_ids().collect()
    }

    /// Whether Lua registered a tool named `name`.
    pub fn has_lua_tool(&self, name: &str) -> bool {
        self.session.lua.has_tool(name)
    }

    /// The id the app allocates to its next turn.
    pub fn next_turn_id(&self) -> u64 {
        self.session.conversation.turns.next_id()
    }

    /// Whether the conversation is paused after an interrupted or failed turn.
    pub fn turn_is_paused(&self) -> bool {
        self.session.conversation.turns.pause.is_some()
    }

    /// Whether no input of any stage waits behind the running work.
    pub fn queue_is_empty(&self) -> bool {
        !self.session.queue().has_waiting()
    }

    /// Whether completing the active turn would immediately start a queued
    /// input with non-empty display text.
    pub(crate) fn next_queued_input_starts_turn(&self) -> bool {
        self.session
            .queued_texts()
            .first()
            .is_some_and(|text| !text.is_empty())
    }

    /// What each input that waits behind the running work shows as, first in
    /// line first.
    pub fn queued_texts(&self) -> Vec<String> {
        let queued = self.tui.viewer().map(|viewer| viewer.queued());
        let queued = queued.unwrap_or_default().into_iter();
        queued.map(|input| input.text).collect()
    }

    /// The context note that describes the session now.
    pub fn context_note(&self) -> String {
        self.session.current_context_note_text()
    }

    /// Side-channel: push a synthetic queued message. In production
    /// `queued_inputs` is filled by pressing Enter on the prompt while a
    /// turn is active; the harness short-circuits that flow but honors
    /// the same `MAX_QUEUED_MESSAGES` cap so the fuzz observes the real
    /// drop-on-overflow behavior instead of unbounded growth. Like the prompt,
    /// it never queues an empty submission.
    pub fn push_queued_message(&mut self, text: String) {
        if text.is_empty() {
            return;
        }
        let now = protocol::clock::unix_time_ms(self.session.core.clock.as_ref());
        self.session.queue_mut().try_push(
            crate::app::QueueStage::Turn,
            smelt_harness::session::QueuedInput::request_from_text(text.clone(), text, now),
        );
        self.sync();
    }

    /// Side-channel: seed prompt history without submitting through the engine.
    /// Storybook uses this to open reverse-history UI deterministically.
    pub fn push_history_entry(&mut self, text: String) {
        self.tui.prompt.history.push(text);
    }

    /// Snapshot of the working-status bar's live state. Used by fuzz
    /// invariants that assert phase transitions (e.g. compaction ends with
    /// `animating == false`, `Retrying` event leaves `animating == true`).
    pub fn working_state(&self) -> WorkingSnapshot {
        WorkingSnapshot {
            animating: self.session.working.is_live(),
            busy: self.session.core.busy.is_busy() || self.tui.core.busy.is_busy(),
        }
    }

    /// Accumulated session cost in USD. Used by `TokenUsage` invariants
    /// asserting cost is monotonically non-decreasing.
    pub fn session_cost_usd(&self) -> f64 {
        self.session.conversation.session().session_cost_usd
    }

    /// Current authoritative context-token snapshot for the live history, when
    /// a non-background usage report has set one.
    pub fn context_tokens(&self) -> Option<u32> {
        let conversation = &self.session.conversation;
        conversation
            .session()
            .current_context_tokens(conversation.history_len())
    }

    /// Active context checkpoint prefix length, if compaction installed one.
    /// `TuiApp::set_history` preserves this prefix and merges incoming model
    /// history after it.
    pub fn checkpoint_first_live_index(&self) -> Option<usize> {
        self.session
            .conversation
            .session()
            .checkpoint
            .as_ref()
            .map(|checkpoint| checkpoint.first_live_index)
    }

    /// What joins the model history at the next request or at the end of the
    /// active turn.
    pub fn deferred_history_appends(&self) -> Vec<protocol::HistoryAppend> {
        self.session.conversation.pending.appends().to_vec()
    }

    /// Session history index of the item the active turn submitted.
    pub fn submitted_history_idx(&self) -> Option<usize> {
        self.session
            .conversation
            .active()
            .map(|turn| turn.submitted_history_idx)
    }

    /// Set the configured context window size used by the prompt bar's
    /// percentage display.
    pub fn set_context_window(&mut self, context_window: Option<u32>) {
        self.session.core.config.context_window = context_window;
        self.sync();
    }

    /// Make the permission policy ask before every call to `tool`.
    pub fn require_tool_confirmation(&mut self, tool: &str) {
        let tool = serde_json::to_string(tool).expect("tool name serializes");
        self.run_session_lua(&format!(
            "smelt.extend('permissions.check', 'test.ask.' .. {tool}, function(next, call)
               if call.tool == {tool} then return 'ask' end
               return next(call)
             end)"
        ))
        .expect("extend the permission policy");
    }

    /// Approve every call to `tool` for the rest of the session.
    pub fn approve_tool_for_session(&mut self, tool: &str) {
        self.session
            .core
            .permissions
            .allow(tool, protocol::Access::Full);
        self.sync();
    }

    /// Whether a session approval lets `tool` run at `access`.
    pub(crate) fn tool_allowed(&self, tool: &str, access: protocol::Access) -> bool {
        self.session.core.permissions.allowed(tool, access)
    }

    /// Replace model-picker candidates without selecting a model.
    pub fn set_available_models(&mut self, models: Vec<smelt_core::config::ResolvedModel>) {
        self.session.core.config.available_models = models;
        self.sync();
    }

    /// Install and select one synthetic model for model-backed scenarios.
    pub fn use_model(&mut self, model: smelt_core::config::ResolvedModel) {
        let session = &mut self.session;
        session.core.config.available_models = vec![model.clone()];
        session.core.select_model(
            smelt_core::ActiveModel::from_resolved(&model),
            smelt_core::ModelSelectionSource::CatalogDefault,
        );
        session.publish_selection_signals();
        self.sync();
    }

    pub(crate) fn set_model_selection(&mut self, selection: smelt_core::ModelSelectionState) {
        self.session.core.set_model_selection(selection);
        self.session.publish_selection_signals();
        self.sync();
    }

    pub(crate) fn replace_active_model(&mut self, model: smelt_core::ActiveModel) {
        let mut selection = self.session.core.config.model_selection.clone();
        selection.active = Some(model);
        self.session.core.set_model_selection(selection);
        self.session.publish_selection_signals();
        self.sync();
    }

    pub(crate) fn set_request_audit(&mut self, mode: protocol::RequestAuditMode) {
        self.session.core.config.request_audit = mode;
        self.sync();
    }

    pub(crate) fn set_configured_agent_mode(&mut self, mode: protocol::AgentMode) {
        self.session.core.config.mode = mode;
        self.sync();
    }

    /// Gives the agent the built-in skills and those on the disk of the test.
    pub(crate) fn read_skills(&mut self) {
        let env = &self.session.core.env;
        let skills = smelt_core::skills::SkillLoader::read(env, &env.cwd());
        self.session.core.prompt_inputs.skills = skills.into();
        self.sync();
    }

    /// Number of transcript blocks. Used by event invariants that assert
    /// a block was pushed.
    pub fn transcript_block_count(&self) -> usize {
        self.tui.transcript.history().blocks().len()
    }

    /// Number of approvals open in a dialog.
    pub fn open_confirm_count(&self) -> usize {
        usize::from(self.first_open_confirm().is_some())
    }

    /// The approval open in a dialog. Used by the resolve
    /// side-channel to pick a victim deterministically.
    pub(crate) fn first_open_confirm(&self) -> Option<&str> {
        let open = self.tui.overlays.open_approval.as_ref();
        open.map(|(_, request)| request.as_str())
    }

    /// Number of dialogs the agent has waiting.
    /// They get replayed on the next idle tick. Used to confirm the
    /// `should_queue` branch in `dispatch_control` was actually hit.
    pub fn pending_deferred_dialog_count(&self) -> usize {
        self.tui.overlays.deferred_dialogs().iter().count()
    }

    /// Slice of `Action`s appended since `idx`. PostChecks use this to
    /// count or inspect specific `UiCommand` variants without each one
    /// growing a dedicated Snapshot field per variant. Pair with
    /// `Snapshot::action_count`: capture the index before dispatch, then
    /// call `actions_since(pre.action_count)` after.
    pub fn actions_since(&self, idx: usize) -> &[Action] {
        let len = self.actions.len();
        let start = idx.min(len);
        &self.actions[start..len]
    }

    /// Side-channel: resolve the first pending confirm with `Yes` or
    /// `No`. Mirrors what the Lua dialog calls into via
    /// `lua_handlers::handle_dialog_decision` without going through the
    /// Lua layer. Returns `true` when a confirm was consumed.
    pub fn resolve_first_confirm(&mut self, approve: bool, message: Option<String>) -> bool {
        let choice = if approve {
            smelt_transcript::transcript_model::ConfirmChoice::Yes
        } else {
            smelt_transcript::transcript_model::ConfirmChoice::No
        };
        self.resolve_first_confirm_with(choice, message)
    }

    /// Resolve the first pending confirm with "allow for this session".
    pub(crate) fn resolve_first_confirm_for_session(&mut self) -> bool {
        self.resolve_first_confirm_with(
            smelt_transcript::transcript_model::ConfirmChoice::Session,
            None,
        )
    }

    /// Resolve the first pending confirm with "allow `<path>` for this session".
    pub(crate) fn resolve_first_confirm_for_session_path(&mut self) -> bool {
        self.resolve_first_confirm_with(
            smelt_transcript::transcript_model::ConfirmChoice::SessionPath,
            None,
        )
    }

    fn resolve_first_confirm_with(
        &mut self,
        choice: smelt_transcript::transcript_model::ConfirmChoice,
        message: Option<String>,
    ) -> bool {
        let Some(request) = self.first_open_confirm().map(str::to_owned) else {
            return false;
        };
        let settled = self
            .tui
            .answer_approval(&request, protocol::ask::Approval { choice, message });
        self.tui.pump_lua();
        self.drain_cmd();
        settled
    }

    /// Whether the engine ask with this id still has a response callback.
    pub fn ask_is_pending(&self, id: u64) -> bool {
        let shared = self.session.lua.shared();
        shared
            .ask_callbacks
            .lock()
            .is_ok_and(|callbacks| callbacks.contains_key(&id))
    }

    /// Smallest pending `smelt.engine.ask` callback id, if any.
    /// Stories that drive `/btw` or other ask flows use this to
    /// pair their synthesised `EngineAskResponse` to the right id.
    pub fn pending_ask_id(&self) -> Option<u64> {
        let shared = self.session.lua.shared();
        let cbs = shared.ask_callbacks.lock().ok()?;
        cbs.keys().min().copied()
    }

    /// Working directory string the live app uses (captured at
    /// construction). Stories that seed persisted-session fixtures
    /// match this value into catalog metadata so the resume dialog's
    /// workspace filter keeps the seeded entries.
    pub fn cwd_str(&self) -> &str {
        self.session.lifecycle.workspace.cwd()
    }

    /// Record `content` as read from `path`, as `read_file` does, so edit
    /// tools treat the file as seen.
    pub fn record_file_read(&self, path: &str, content: &str) {
        let core = &self.session.core;
        let revision = core
            .workspace
            .metadata(std::path::Path::new(path))
            .map_or(0, |metadata| metadata.revision);
        core.files
            .record_read(path, content.to_string(), (0, content.len()), revision);
    }

    pub fn runtime_home(&self) -> &std::path::Path {
        self.tui.core.env.home()
    }

    pub fn runtime_dir(&self) -> &std::path::Path {
        self.tui.core.env.runtime_dir()
    }

    pub(crate) fn runtime_cache_root(&self) -> std::path::PathBuf {
        self.tui.core.env.cache_dir().clone()
    }

    pub fn publish_public_status(&mut self) {
        self.session.publish_public_status();
        self.sync();
    }

    pub fn public_status_path(&self) -> Option<&std::path::Path> {
        self.session.public_status_path()
    }

    pub(crate) fn session_storage_root(&self) -> &std::path::Path {
        self.session.core.sessions.state_root()
    }

    /// Resume a canonical session through the app's normal storage path.
    /// Shows the saved session `id`. Returns whether it opened.
    pub(crate) fn resume_session(&mut self, id: &str) -> bool {
        self.show_session(id);
        self.wait_for_session_lifecycle();
        self.session.conversation.id() == id
    }

    pub(crate) fn ensure_writer_ready(&mut self) {
        if !self.session.conversation.open().has_saver() {
            self.session
                .conversation
                .open_mut()
                .claim_writer_access(None)
                .expect("start fixture writer");
        }
        self.wait_for_writer_startup();
        self.sync();
    }

    pub(super) fn wait_for_writer_startup(&mut self) {
        let deadline = super::wait_deadline();
        while self.session.conversation.open().writer_is_opening() {
            self.session.drain_persist_reports();
            super::assert_before(deadline, "writer startup");
            std::thread::sleep(super::POLL_INTERVAL);
        }
    }

    pub(crate) fn wait_for_session_lifecycle(&mut self) {
        let deadline = super::wait_deadline() + smelt_session::writer::DEFAULT_PERSISTENCE_DEADLINE;
        while self.session.conversation.open().writer_is_opening() {
            self.session.drain_persist_reports();
            if let Some(event) = self.session.take_event() {
                self.session.handle_event(event);
            } else {
                super::assert_before(deadline, "session lifecycle");
                std::thread::sleep(super::POLL_INTERVAL);
            }
        }
        self.sync();
    }

    pub fn mark_project_trusted(&self, cwd: &std::path::Path) -> Result<String, String> {
        self.session.lua.mark_project_trusted(cwd)
    }

    /// Prompt cursor byte offset in source space.
    pub fn prompt_cpos(&self) -> usize {
        self.tui
            .ui
            .win(crate::app::PROMPT_WIN)
            .map(|w| w.cpos())
            .unwrap_or(0)
    }

    pub(crate) fn prompt_endpoint(&self) -> usize {
        self.tui.prompt_win().effective_endpoint()
    }

    pub fn prompt_source(&self) -> String {
        self.tui
            .ui
            .buf(crate::app::PROMPT_EDIT_BUF)
            .map(|buf| buf.source().to_string())
            .unwrap_or_default()
    }

    pub(crate) fn prompt_attachment_count(&self) -> usize {
        self.tui
            .ui
            .buf(crate::app::PROMPT_EDIT_BUF)
            .map_or(0, |buf| buf.attachments.len())
    }

    pub(crate) fn configure_prompt_inputs(
        &mut self,
        system_prompt_override: Option<String>,
        instructions: &str,
    ) {
        self.read_skills();
        let inputs = &mut self.session.core.prompt_inputs;
        inputs.system_prompt_override = system_prompt_override;
        inputs.instructions = Some(instructions.into());
        self.sync();
    }

    /// The `task_label` signal once the app published its state.
    pub(crate) fn task_label(&mut self) -> String {
        self.tui.publish_diff_signals();
        self.tui
            .core
            .signals
            .get("task_label")
            .expect("task_label is declared")
    }

    /// Snapshot one well-known window without exposing the mutable UI tree.
    pub fn window_snapshot(&self, id: WinId) -> Option<WindowSnapshot> {
        let win = self.tui.ui.win(id)?;
        let source_len = self.tui.ui.buf(win.buf).map_or(0, |buf| buf.source().len());
        Some(WindowSnapshot {
            cpos: win.cpos(),
            source_len,
            vim_mode: win.vim_mode(),
            selection_anchor: win.selection_anchor(),
            viewport: win.viewport,
            gutter_pad_left: win.config().gutters.pad_left,
        })
    }

    pub(crate) fn paint_rect(&self, id: smelt_edit::PaintId) -> Option<smelt_edit::Rect> {
        self.tui.ui.paint_rect(id)
    }

    pub(crate) fn split_rect(&self, win: WinId) -> Option<smelt_edit::Rect> {
        self.tui.ui.split_rect(win)
    }

    /// Effective prompt selection after Vim visual-mode normalization.
    pub fn prompt_selection_range(&self) -> Option<(usize, usize)> {
        let buf = self.tui.ui.buf(crate::app::PROMPT_EDIT_BUF)?;
        let win = self.tui.ui.win(crate::app::PROMPT_WIN)?;
        win.selection_range_in(buf, buf.source())
    }

    /// Whether paste should target prompt insertion or replace its active selection.
    pub fn prompt_paste_target_ready(&self, selection_range: Option<(usize, usize)>) -> bool {
        if self.prompt_text_input_ready() {
            return true;
        }
        if selection_range.is_none() || self.tui.ui.any_drag_active() {
            return false;
        }
        let state = self.state();
        matches!(state.app_focus, AppFocus::Prompt)
            && !state.agent_running
            && !state.cmdline_open
            && state.focused_overlay.is_none()
            && state.active_modal.is_none()
            && state.picker_count == 0
            && state.term_focused
    }

    fn prompt_input_ready_base(&self, allow_pending_chord: bool) -> bool {
        if self.tui.lua.shared().has_pending_callbacks() {
            // They run before the next input, and can edit the prompt.
            return false;
        }
        let state = self.state();
        if !matches!(state.app_focus, AppFocus::Prompt)
            || state.agent_running
            || state.cmdline_open
            || state.focused_overlay.is_some()
            || state.active_modal.is_some()
            || state.picker_count > 0
            || !state.term_focused
        {
            return false;
        }
        let Some(win) = self.tui.ui.win(crate::app::PROMPT_WIN) else {
            return false;
        };
        if win.vim_enabled() && !matches!(win.vim_mode(), VimMode::Insert) {
            return false;
        }
        if win.selection_anchor().is_some()
            || win.effective_endpoint() != win.cpos()
            || (!allow_pending_chord && self.tui.timers.pending_chord.is_some())
        {
            return false;
        }
        !self.tui.ui.any_drag_active()
    }

    /// Whether plain text input, a printable key or paste, should edit the
    /// prompt with no overlay/cmdline/selection/key-capture semantics in front
    /// of it. A visible placeholder does not change this.
    pub fn prompt_text_input_ready(&self) -> bool {
        self.prompt_input_ready_base(false)
    }

    pub(crate) fn prompt_text_input_ready_for_turn_probe(&self) -> bool {
        // The turn-end probe intentionally preserves a stale Lua chord prefix,
        // such as the first Esc of the global Esc-Esc binding. The next
        // ordinary text key must decay that prefix and still edit the prompt,
        // so do not pre-filter those cases out of the probe.
        self.prompt_input_ready_base(true)
    }

    pub fn prompt_plain_char_has_lua_keymap(&self, ch: char) -> bool {
        let chain = self.tui.keymap_chain();
        self.tui
            .lua
            .shared()
            .keymaps()
            .has_binding(&chain.frames(), &ch.to_string())
    }

    pub fn model_history(&self) -> Vec<protocol::HistoryItem> {
        self.session.model_history()
    }

    pub(crate) fn assemble_system_prompt(&self) -> String {
        self.session.system_prompt()
    }

    pub(crate) fn discard_turn(&mut self, end: smelt_harness::session::turn::TurnEnd) {
        self.session.discard_turn(end);
        self.sync();
    }

    pub fn save_session_and_flush(&mut self) {
        // Harness callers immediately inspect or reopen the exact generation.
        // Use one completion barrier that tolerates a contended test runner
        // instead of proceeding after the production persistence deadline.
        self.session
            .save_session_and_flush_with_timeout(std::time::Duration::from_secs(120));
        self.sync();
    }

    pub(crate) fn finalize_graceful_shutdown(&mut self) -> Result<(), String> {
        let done = self.session.finalize_graceful_shutdown();
        self.sync();
        done
    }

    pub(crate) fn save_session(&mut self) {
        self.session.save_session();
        self.sync();
    }

    /// Stalls the persistence actor until the returned sender is dropped or
    /// sent to.
    #[cfg(test)]
    pub(crate) fn pause_persistence(&self) -> std::sync::mpsc::Sender<()> {
        self.session.conversation.open().pause_persistence()
    }

    pub(crate) fn flush_persist(&mut self) -> smelt_session::writer::PersistenceFlushOutcome {
        let done = self.session.flush_persist();
        self.sync();
        done
    }

    pub(crate) fn session_document_has_unflushed_work(&self) -> bool {
        self.session.session_document_has_unflushed_work()
    }

    pub(crate) fn session_is_read_only(&self) -> bool {
        self.session.session_is_read_only()
    }

    /// Saves `session` with the transcript of its history, then resumes it
    /// from the store.
    pub(crate) fn load_session(&mut self, session: smelt_session::Session) {
        self.store_session(&session);
        assert!(self.resume_session(&session.id), "resume session fixture");
    }

    /// Saves `session` with the transcript of its history to the store.
    pub(crate) fn store_session(&self, session: &smelt_session::Session) {
        let transcript =
            smelt_core::history_blocks::build_transcript_from_session(&self.session.lua, session);
        let records = transcript.history.block_records();
        crate::session_fixtures::save_session(&self.session.core.sessions, session, &records);
    }

    pub(crate) fn fork_session(&mut self) {
        self.sync();
        let source = self.session.conversation.id().to_owned();
        self.run_lua_result("smelt.session.fork()")
            .expect("fork session");
        self.wait_until("the fork is shown", |app| {
            app.session.conversation.id() != source
        });
        self.wait_for_session_lifecycle();
    }

    pub(crate) fn reset_session(&mut self) {
        self.sync();
        self.tui.show_new_session().expect("start over");
        self.sync();
    }

    /// Shows the session's whole history in the transcript.
    pub(crate) fn show_history(&mut self) {
        self.session.rebuild_transcript_from_history();
        self.sync();
    }

    pub(crate) fn set_settings(&mut self, settings: smelt_core::config::ResolvedSettings) {
        set_settings(&mut self.session, settings.clone());
        set_settings(&mut self.tui, settings);
        self.sync();
    }

    pub(crate) fn set_startup_setting_override(
        &mut self,
        key: String,
        value: smelt_core::config::SettingValue,
    ) {
        for part in self.parts() {
            let settings = &mut part.core_mut().startup_overrides.settings;
            settings.insert(key.clone(), value.clone());
        }
    }

    pub(crate) fn commit_request_history_item(
        &mut self,
        item: protocol::HistoryItem,
        block: Option<smelt_transcript::transcript_model::Block>,
    ) -> protocol::ModelHistorySource {
        let done = self.session.commit_request_history_item(item, block);
        self.sync();
        done
    }

    pub(crate) fn history_note_to_block(
        &self,
        note: &protocol::HistoryNote,
    ) -> Option<smelt_transcript::transcript_model::Block> {
        smelt_core::history_blocks::history_note_to_block(&self.session.lua, note)
    }

    pub(crate) fn session_append_history(&mut self, item: protocol::HistoryItem) {
        self.session.session_append_history(item);
        self.sync();
    }

    pub fn handle_job_completed(
        &mut self,
        id: String,
        exit_code: Option<i32>,
        termination: protocol::JobTermination,
    ) {
        self.session
            .handle_job_completed(smelt_tools::process::JobCompletion {
                id,
                name: None,
                exit_code,
                termination,
                output: String::new(),
            });
        self.wait_for_writer_startup();
        self.sync();
    }

    pub(crate) fn record_visible_token_usage(&mut self, usage: protocol::TokenUsage) {
        self.session.record_visible_token_usage(usage);
        self.sync();
    }

    pub fn focus_transcript(&mut self) {
        self.tui.app_focus = AppFocus::Content;
        self.tui.ui.set_focus(crate::app::TRANSCRIPT_WIN);
    }

    pub(crate) fn focus_prompt(&mut self) {
        self.tui.app_focus = AppFocus::Prompt;
        self.tui.ui.set_focus(crate::app::PROMPT_WIN);
    }

    pub(crate) fn active_docked_dialog(&self) -> Option<smelt_edit::ContainerId> {
        self.tui.active_docked_dialog()
    }

    pub(crate) fn notification_win(&self) -> Option<WinId> {
        self.tui.ui.named_win("smelt.toast")
    }

    /// Observe the bundled controller after delivery, including a paused toast.
    pub(crate) fn toast(&mut self) -> Option<Toast> {
        self.sync();
        self.tui.drain_signals_pending();
        let item = self
            .eval_lua::<Option<mlua::Table>>("return smelt.state.get('smelt.toasts').current")
            .unwrap()?;
        Some(Toast {
            summary: item.get("summary").unwrap(),
            kind: smelt_core::messages::MessageKind::parse(&item.get::<String>("kind").unwrap())
                .unwrap(),
            sticky: item.get("sticky").unwrap(),
            scope: item.get("scope").unwrap(),
            operation: item.get("operation").unwrap(),
            session_id: item.get("session_id").unwrap(),
        })
    }

    pub(crate) fn notify_error(&mut self, message: String) {
        self.tui.notify_error(message);
        self.tui.drain_signals_pending();
    }

    pub(crate) fn notify_application_error_sticky(&mut self, message: String) {
        self.tui
            .notify_error_sticky(NotificationScope::Application, message);
        self.tui.drain_signals_pending();
    }

    pub(crate) fn notify_workspace_error_sticky(&mut self, message: String) {
        self.tui.notify_workspace_error_sticky(message);
    }

    pub(crate) fn notify_session_error_sticky(&mut self, message: String) {
        let scope = NotificationScope::Session(self.session_id());
        self.tui.notify_error_sticky(scope, message);
    }

    pub(crate) fn recheck_confirms(&mut self) {
        self.session.recheck_confirms();
        self.sync();
    }

    pub(crate) fn mode_pending(&self) -> bool {
        self.session.mode_pending()
    }

    pub(crate) fn public_status_state_reason(
        &self,
    ) -> (
        smelt_control::public_status::PublicState,
        Option<smelt_control::public_status::PublicReason>,
    ) {
        self.session.status_reason()
    }

    pub(crate) fn set_terminal_focus(&mut self, focused: bool) {
        self.tui.set_terminal_focus(focused);
        self.sync();
    }

    pub(crate) fn apply_model(&mut self, key: &str, record: bool) {
        let active = self.session.core.resolve_model(key).unwrap();
        self.session.apply_resolved_model(active, record);
        self.sync();
    }

    pub(crate) fn fast_mode(&self) -> bool {
        self.session.fast_mode()
    }

    pub(crate) fn set_fast_mode(&mut self, enabled: bool) {
        self.session.set_fast_mode(enabled);
        self.sync();
    }

    pub(crate) fn warn_if_api_base_normalized(&mut self) {
        self.session.warn_if_api_base_normalized();
        self.sync();
    }

    pub(crate) fn handle_managed_auth_checked(
        &mut self,
        snapshots: Vec<(
            smelt_llm::auth::AuthProvider,
            Option<u64>,
            Vec<protocol::ModelMetadata>,
        )>,
    ) {
        self.session.handle_managed_auth_checked(snapshots);
        self.sync();
    }

    #[cfg(test)]
    pub(crate) fn install_http_client(&mut self, client: engine::HttpClient) {
        self.session.install_http_client(client);
        self.sync();
    }

    #[cfg(test)]
    pub(crate) fn refresh_context_window_twice(&mut self, api_key_env: &str) {
        self.session
            .core
            .config
            .active_model_mut()
            .expect("test app has an active model")
            .api_key_env = api_key_env.into();
        self.session.enable_context_window_refresh();
        self.session.request_context_window(
            smelt_harness::session::context_window::ContextWindowRequest::Reconcile,
        );
        self.session.request_context_window(
            smelt_harness::session::context_window::ContextWindowRequest::Reconcile,
        );
        self.sync();
    }

    pub(crate) fn active_context_token_identity(&self) -> smelt_session::ContextTokenIdentity {
        self.session.active_context_token_identity()
    }

    /// Rewinds as a user of the UI does, and takes what comes back to the
    /// empty prompt: its text and images.
    pub(crate) fn rewind_to_history(
        &mut self,
        history_idx: usize,
    ) -> Option<(String, Vec<(String, String)>)> {
        self.rewind_to_history_index(history_idx);
        self.wait_for_rewind();
        let mut prompt = crate::input::prompt_ctx_mut(&mut self.tui.ui);
        let back = smelt_harness::session::typed::prompt(&prompt.buf.attached_text(), true);
        self.tui.prompt.input.clear(&mut prompt);
        let images = back.images.into_iter();
        (!back.text.is_empty()).then(|| {
            let images = images.map(|image| (image.label, image.url)).collect();
            (back.text, images)
        })
    }

    /// Rewinds to the first message, and leaves the prompt empty.
    pub(crate) fn rewind_to_start(&mut self) {
        let is_user =
            |item: &protocol::HistoryItem| matches!(item, protocol::HistoryItem::User { .. });
        let first = self.session_history().iter().position(is_user);
        let first = first.expect("a message to rewind to");
        self.rewind_to_history(first);
        let notice = self.toast().map(|notice| notice.summary);
        assert_eq!(self.session_history().len(), first, "{notice:?}");
    }

    pub(crate) fn publish_history_delta(
        &mut self,
        kind: smelt_harness::session::history::HistoryDeltaKind,
    ) {
        self.session.publish_history_delta(kind);
        self.sync();
    }

    pub(crate) fn bump_epoch(&mut self, name: &str) {
        self.session.bump_epoch(name);
        self.sync();
        self.tui.pump_lua();
    }

    pub(crate) fn publish_input_submit(&mut self, text: &str) {
        for part in self.parts() {
            let signals = &mut part.core_mut().signals;
            signals.emit_dyn("input_submit", std::rc::Rc::new(text.to_string()));
            part.pump_lua();
        }
        self.drive_lua_tasks();
    }

    pub(crate) fn configure_active_model_fast_mode(
        &mut self,
        provider_type: &str,
        supported: bool,
    ) {
        let model = self
            .session
            .core
            .config
            .active_model_mut()
            .expect("test app has an active model");
        model.provider_type = provider_type.to_string();
        model.config.supports_fast_mode = Some(supported);
        self.sync();
    }

    pub(crate) fn set_active_model_fast_mode_support(&mut self, supported: bool) {
        self.session
            .core
            .config
            .active_model_mut()
            .expect("test app has an active model")
            .config
            .supports_fast_mode = Some(supported);
        self.sync();
    }

    pub(crate) fn model_history_messages(&self) -> Vec<protocol::Message> {
        self.session
            .model_history_messages()
            .expect("read model history")
    }

    pub(crate) fn start_next_queued_input_if_idle(&mut self) -> bool {
        let done = self.session.start_next_queued_input_if_idle();
        self.sync();
        done
    }

    pub(crate) fn placeholder_text(&mut self, win: WinId) -> Option<String> {
        self.tui.placeholder_text(win)
    }

    pub(crate) fn resume_argv(&self) -> Option<Vec<String>> {
        self.tui.resume_argv()
    }

    pub(crate) fn restart_argv(&self) -> Option<Vec<String>> {
        self.tui.restart().map(|next| next.argv)
    }

    pub(crate) fn set_session_title(
        &mut self,
        title: String,
        slug: String,
        target_history_len: Option<usize>,
    ) {
        self.session
            .set_session_title(title, slug, target_history_len);
        self.sync();
    }

    pub(crate) fn notify_session_save_failure(&mut self, session_id: &str, message: &str) {
        self.session
            .notify_session_save_failure(session_id, message);
        self.sync();
    }

    pub(crate) fn dismiss_session_save_failure_notification(&mut self, session_id: &str) {
        self.session
            .dismiss_session_save_failure_notification(session_id);
        self.sync();
    }

    pub(crate) fn session_history_range(
        &self,
        range: std::ops::Range<usize>,
    ) -> Vec<protocol::HistoryItem> {
        self.session
            .session_history_range(range)
            .expect("read session history range")
    }

    pub(crate) fn apply_history_append_to_history(
        &mut self,
        append: &protocol::HistoryAppend,
    ) -> protocol::HistoryAppendResult {
        let done = self.session.apply_history_append_to_history(append);
        self.sync();
        done
    }

    pub(crate) fn rewind_history(
        &mut self,
        index: usize,
        truncate: bool,
        identity: smelt_session::ContextTokenIdentity,
    ) {
        self.session
            .conversation
            .rewind_history(index, truncate, identity)
            .expect("prepare harness rewind count");
        self.sync();
    }

    pub(crate) fn session_set_checkpoint(
        &mut self,
        checkpoint: Option<smelt_session::ContextCheckpoint>,
    ) {
        self.session.session_set_checkpoint(checkpoint);
        self.sync();
    }

    /// Rewinds as a user of the UI does.
    pub(crate) fn rewind_to_history_index(&mut self, history_index: usize) {
        let action = smelt_control::Action::Rewind { history_index };
        self.tui.act_in_session("rewind the session", action);
        self.sync();
    }

    pub(crate) fn set_prompt_placeholder_text(&mut self, text: String) {
        self.tui.set_placeholder(crate::app::PROMPT_WIN, text);
    }

    pub(crate) fn managed_model_status(
        &self,
        provider: smelt_llm::auth::AuthProvider,
    ) -> smelt_harness::managed_models::ManagedModelsStatus {
        self.session
            .managed_model_catalog()
            .provider(provider)
            .status
    }

    pub(crate) fn begin_managed_model_refreshes(
        &mut self,
    ) -> Vec<smelt_harness::managed_models::RefreshToken> {
        let done = self.session.begin_managed_model_refreshes();
        self.sync();
        done
    }

    #[cfg(test)]
    pub(crate) fn handle_managed_model_refresh(
        &mut self,
        token: smelt_harness::managed_models::RefreshToken,
        outcome: smelt_llm::auth::ManagedModelsRefreshOutcome,
    ) {
        self.session.handle_managed_models_refresh(token, outcome);
        self.sync();
    }

    #[cfg(test)]
    pub(crate) fn activate_managed_model_retry(
        &mut self,
        token: smelt_harness::managed_models::RefreshToken,
    ) -> bool {
        let done = self.session.activate_managed_model_retry(token);
        self.sync();
        done
    }

    #[cfg(test)]
    pub(crate) fn sync_managed_models(
        &mut self,
        config: &smelt_core::config::Config,
        revision: u64,
    ) -> bool {
        let done = self.session.sync_managed_models(config, revision);
        self.sync();
        done
    }

    /// Saves a session with `records` and resumes it.
    pub(crate) fn resume_saved(&mut self, records: &[smelt_core::TranscriptBlockRecord]) {
        let env = &self.session.core.env;
        let mut session = smelt_session::Session::new(env.pid(), env.cwd());
        let items = (0..records.len()).map(|index| format!("item {index}"));
        let user = |text| protocol::HistoryItem::user(protocol::Content::text(text));
        session.history = items.map(user).collect();
        crate::session_fixtures::save_session(&self.session.core.sessions, &session, records);
        assert!(self.resume_session(&session.id));
    }

    /// Has the UI get every entry of the transcript.
    pub(crate) fn fetch_whole_transcript(&mut self) {
        if let Some(viewer) = self.tui.viewer_mut() {
            viewer.keep_every_entry();
        }
        loop {
            let history = self.tui.transcript.history();
            let viewer = self.tui.viewer();
            let Some(first) = viewer.and_then(|viewer| viewer.earliest(history)) else {
                return;
            };
            self.tui
                .viewer_mut()
                .unwrap()
                .ask_for(protocol::feed::Wanted::before(first));
            self.sync();
        }
    }

    /// The block that previews the summary of a running compaction.
    #[cfg(test)]
    pub(crate) fn compaction_preview_id(&self) -> Option<smelt_core::BlockId> {
        let history = self.session.conversation.records().history();
        let mut blocks = history.blocks().iter().copied();
        blocks.find(|id| history.block_kind(*id) == Some("compaction_preview"))
    }

    /// Handles one event that is ready, in the session or the UI. Returns
    /// whether there was any.
    pub(crate) fn step_app_event(&mut self) -> bool {
        if let Some(event) = self.session.take_event() {
            self.session.handle_event(event);
        } else if let Some(event) = self.take_ui_event() {
            self.tui.handle_event(event);
        } else {
            return false;
        }
        self.sync();
        true
    }

    /// An event that waits for the UI.
    pub(crate) fn take_ui_event(&mut self) -> Option<crate::app::AppEvent> {
        self.tui.events.try_recv().ok()
    }

    #[cfg(test)]
    pub(crate) fn set_context_token_baseline(&mut self, tokens: Option<u32>) {
        if let Some(tokens) = tokens {
            let identity = self.session.active_context_token_identity();
            self.session
                .conversation
                .record_context_tokens(tokens, identity);
        } else {
            self.session.conversation.set_context_token_baseline(None);
        }
        self.sync();
    }

    pub(crate) fn replace_history(&mut self, history: Vec<protocol::HistoryItem>) {
        self.session.conversation.replace_history(history);
        self.sync();
    }

    #[cfg(test)]
    pub(crate) fn set_history_resave_from(&mut self, history_index: usize) {
        self.session
            .conversation
            .document_mut()
            .set_history_resave_from_for_test(history_index);
        self.sync();
    }

    #[cfg(test)]
    pub(crate) fn inject_commit_failure(&self, failure: smelt_store::StoreError) {
        self.session
            .conversation
            .open()
            .inject_commit_failure(failure);
    }

    pub(crate) fn set_mode(&mut self, mode: protocol::AgentMode) {
        self.session.set_mode(mode, false);
        self.sync();
    }

    // Focused white-box probes are read-only and domain-scoped. Integration
    // actions stay on TestApp so tests cannot mutate the whole application.
    pub(crate) fn ui_probe(&self) -> &smelt_edit::Ui {
        &self.tui.ui
    }

    pub(crate) fn conversation_probe(&self) -> &smelt_harness::session::conversation::Conversation {
        &self.session.conversation
    }

    pub(crate) fn core_probe(&self) -> &smelt_core::Core {
        &self.tui.core
    }

    pub(crate) fn lua_probe(&self) -> &smelt_core::lua::LuaController<crate::lua::LuaRuntime> {
        &self.tui.lua
    }

    pub(crate) fn overlays_probe(&self) -> &crate::app::overlay_runtime::OverlayRuntime {
        &self.tui.overlays
    }

    pub(crate) fn workspace_probe(&self) -> &smelt_harness::lifecycle::Workspace {
        &self.session.lifecycle.workspace
    }

    pub(crate) fn prompt_probe(&self) -> &crate::app::prompt_runtime::PromptRuntime {
        &self.tui.prompt
    }

    pub(crate) fn working_probe(&self) -> &smelt_harness::session::working::WorkingState {
        &self.session.working
    }

    pub(crate) fn timers_probe(&self) -> &crate::app::Timers {
        &self.tui.timers
    }

    pub(crate) fn auto_reload_probe(&self) -> &smelt_harness::lifecycle::AutoReload {
        &self.tui.lifecycle.auto_reload
    }

    pub(crate) fn paint_registry_probe(&self) -> &crate::lua::paint::PaintRegistry {
        &self.tui.paint_registry
    }
}
